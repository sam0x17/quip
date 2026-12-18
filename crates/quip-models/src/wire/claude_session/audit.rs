//! The per-step audit (CT §12.1): what Claude Code says it sent, from its
//! own request records, checked against what Quip wrote.
//!
//! With persistence on (`audit = "records"`), Claude Code appends records
//! to the session file it resumed. After the process exits, and before the
//! step directory goes, the lines Quip didn't write are read into
//! [`Records`]:
//!
//! - `api-request`: one per HTTP request, with the model, betas,
//!   `max_tokens`, thinking and `context_management` (`params`, an object
//!   since 2.1.341, a JSON string before), the message digests (`tail`)
//!   after the `keep` messages of an earlier request (`base`), and the
//!   shape's hash;
//! - `api-request-shape`: the system blocks without the billing block, and
//!   the tools as sent;
//! - `api-request-blob`: a message the file doesn't hold, such as the
//!   context lines' system message, by the hash `tail` names it with;
//! - `api-request-route`: the provider and credential kind, as labels;
//! - the attachment lines Claude Code added itself: `thinking_stripped`
//!   after its hidden strip-and-resend, or its own `environment`, `model`
//!   or `date` line when a pinned one didn't match.
//!
//! [`audit`] compares them with the step's [`Expectations`]: exactly one
//! request and no strip; no context line of Claude Code's own, except a
//! `date` line for today when the step pinned yesterday, the UTC date
//! having turned while the step ran ([`Finding::DateRolled`]), whose note
//! after the final message is then no changed message either; the system,
//! tools and model on every request, including resends; the initial
//! `max_tokens`, thinking and `context_management`; each initial message, by the
//! digest Claude Code computes ([`digest`]: SHA-256 of `{role, content}`
//! without `cache_control`, keys sorted, compact, numbers as JavaScript
//! prints them) or, for the system message, through its blob; and the
//! credential label. Claude Code reads the session file and Quip's tools
//! with `JSON.parse`, which holds every number as a double, so an integer
//! beyond ±2^53 reaches the API, and its digest, rounded:
//! [`js_normalized`] gives what Claude Code holds, which the encoder writes
//! and the expectations compare. Each difference is a [`Finding`], named, never with
//! content; [`AuditReport::verdict`] is the drift response (CT §12.4).
//!
//! With `audit = "debug-log"`, only the two hidden-resend lines of Claude
//! Code's debug log are looked for ([`scan_debug_log`]): the variant
//! detects resends and checks nothing else.
//!
//! The records hold digests and labels, and the blobs hold messages; none
//! of it is logged, and the `Debug` of each type shows counts only.

use super::Audit;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, fmt, fmt::Write as _};

/// The debug-log line of the hidden strip-and-resend after a 400 naming a
/// thinking signature (CT §11.2).
pub const STRIP_LINE: &str = "stripping all thinking blocks and retrying";

/// The debug-log line of the hidden resend after any other 400.
pub const RESEND_LINE: &str = "sending the request again without the";

/// One `api-request` record.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RequestRecord {
    pub shape_hash: Option<String>,
    /// `params` as an object, whichever way the version wrote it.
    pub params: Value,
    /// The earlier request whose first `keep` messages this one repeats.
    pub base: Option<String>,
    pub keep: u64,
    /// The digests of the messages after the kept ones.
    pub tail: Vec<String>,
    pub query_source: Option<String>,
}

/// The lines Claude Code appended to a step's session file.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Records {
    pub requests: Vec<RequestRecord>,
    /// `(shapeHash, shape)`.
    pub shapes: Vec<(String, Value)>,
    /// `(hash, message)`.
    pub blobs: Vec<(String, Value)>,
    /// The credential labels of `api-request-route`, other than
    /// `unrecorded`.
    pub credentials: Vec<String>,
    /// The provider labels of `api-request-route`, other than `unrecorded`.
    pub providers: Vec<String>,
    /// The objects of the attachment lines Claude Code appended.
    pub attachments: Vec<Value>,
    /// Lines appended in all.
    pub lines: usize,
}

impl fmt::Debug for Records {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Records")
            .field("requests", &self.requests.len())
            .field("shapes", &self.shapes.len())
            .field("blobs", &self.blobs.len())
            .field("credentials", &self.credentials)
            .field("providers", &self.providers)
            .field("attachments", &self.attachments.len())
            .field("lines", &self.lines)
            .finish()
    }
}

impl fmt::Debug for RequestRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestRecord")
            .field("keep", &self.keep)
            .field("tail", &self.tail.len())
            .field("base", &self.base.is_some())
            .finish_non_exhaustive()
    }
}

fn label(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| *text != "unrecorded" && text.len() <= 64)
        .map(str::to_owned)
}

impl Records {
    /// The records among `bytes`' lines after the first `written`, the ones
    /// Quip wrote. A line that doesn't parse is skipped.
    pub fn parse(bytes: &[u8], written: usize) -> Self {
        let mut records = Self::default();
        for line in bytes
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .skip(written)
        {
            records.lines += 1;
            let Ok(value) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            match value["type"].as_str() {
                Some("api-request") => {
                    let params = match &value["params"] {
                        Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
                        other => other.clone(),
                    };
                    records.requests.push(RequestRecord {
                        shape_hash: value["shapeHash"].as_str().map(str::to_owned),
                        params,
                        base: value["base"].as_str().map(str::to_owned),
                        keep: value["keep"].as_u64().unwrap_or(0),
                        tail: value["tail"]
                            .as_array()
                            .map(|tail| {
                                tail.iter()
                                    .map(|digest| digest.as_str().unwrap_or_default().to_owned())
                                    .collect()
                            })
                            .unwrap_or_default(),
                        query_source: value["querySource"].as_str().map(str::to_owned),
                    });
                }
                Some("api-request-shape") => {
                    if let Some(hash) = value["shapeHash"].as_str() {
                        records
                            .shapes
                            .push((hash.to_owned(), value["shape"].clone()));
                    }
                }
                Some("api-request-blob") => {
                    if let Some(hash) = value["hash"].as_str() {
                        records
                            .blobs
                            .push((hash.to_owned(), value["message"].clone()));
                    }
                }
                Some("api-request-route") => {
                    records.credentials.extend(label(&value["credential"]));
                    records.providers.extend(label(&value["provider"]));
                }
                Some("attachment") => records.attachments.push(value["attachment"].clone()),
                _ => {}
            }
        }
        records.credentials.dedup();
        records.providers.dedup();
        records
    }

    /// Whether Claude Code stripped thinking and sent again.
    pub fn thinking_stripped(&self) -> bool {
        self.attachments
            .iter()
            .any(|object| object["type"] == "thinking_stripped")
    }

    /// A resend can drop a beta or thinking blocks. It must still use the
    /// same model, system and tools. A shape can be shared by many requests.
    fn check_requests(&self, expected: &Expectations) -> RequestCheck {
        let mut check = RequestCheck::default();
        let mut referenced = HashMap::new();
        for request in &self.requests {
            check.model_changed |=
                request.params["model"].as_str() != Some(expected.model.as_str());
            if let Some(hash) = &request.shape_hash {
                referenced.insert(hash, false);
            } else {
                check.missing_shape = true;
            }
        }
        let tools = js_normalized(&Value::Array(expected.tools.clone()));
        for (hash, shape) in &self.shapes {
            let Some(seen) = referenced.get_mut(hash) else {
                continue;
            };
            *seen = true;
            check.system_changed |= !system_matches(&shape["system"], expected);
            if check.tool_change.is_none() {
                check.tool_change = tool_difference(&recorded_tools(shape), &tools);
            }
        }
        check.missing_shape |= referenced.values().any(|seen| !seen);
        check
    }

    /// Only for the step's error message. Keep calibration labels stable.
    pub(super) fn tool_change(&self, expected: &Expectations) -> Option<&'static str> {
        self.check_requests(expected).tool_change
    }

    fn blob(&self, hash: &str) -> Option<&Value> {
        self.blobs
            .iter()
            .find(|(seen, _)| seen == hash)
            .map(|(_, message)| message)
    }
}

#[derive(Default)]
struct RequestCheck {
    missing_shape: bool,
    system_changed: bool,
    tool_change: Option<&'static str>,
    model_changed: bool,
}

/// What one step should have sent.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Expectations {
    /// The wire model, without a `[1m]` suffix.
    pub model: String,
    pub max_tokens: Option<u64>,
    /// `thinking.type`, when calibration recorded it.
    pub thinking_type: Option<String>,
    /// `thinking.display`, when the step asked for one.
    pub thinking_display: Option<String>,
    /// `context_management`, when calibration recorded it.
    pub context_management: Option<Value>,
    /// Claude Code's SDK identity line, when calibration recorded it; else
    /// the first system block isn't checked.
    pub sdk_line: Option<String>,
    pub system_prompt: String,
    /// The tools as Claude Code sends them, `{name, description,
    /// input_schema}`, in the MCP server's order.
    pub tools: Vec<Value>,
    /// [`super::Encoded::request_messages`].
    pub messages: Vec<Value>,
    /// The credential label the profile should show, if known.
    pub credential: Option<String>,
    /// The date the step's `date` line carries, `YYYY-MM-DD`.
    pub date: Option<String>,
}

impl fmt::Debug for Expectations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Expectations")
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field("tools", &self.tools.len())
            .field("messages", &self.messages.len())
            .finish_non_exhaustive()
    }
}

/// One difference between the records and the expectations: a name and
/// indexes, never content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    /// No request record: persistence is off or the version stopped
    /// writing them.
    MissingRecords,
    /// More than one request: a hidden resend (CT §11.2).
    ExtraRequests(usize),
    /// Claude Code stripped thinking and sent again.
    ThinkingStripped,
    /// The system blocks differ from the SDK line and Quip's prompt.
    SystemChanged,
    /// The tools differ from Quip's.
    ToolsChanged,
    /// A request parameter differs: `model`, `max_tokens`, `thinking` or
    /// `context_management`.
    ParamsChanged(&'static str),
    /// The messages differ from Quip's, from this index on (`None`: the
    /// request repeated an earlier one's).
    MessagesChanged(Option<usize>),
    /// Claude Code wrote its own context line of this kind.
    ContextLine(String),
    /// Claude Code wrote its own `date` line for today where the step
    /// pinned an earlier date: the UTC date turned while the step ran.
    DateRolled,
    /// The credential label isn't the profile's.
    CredentialLabel,
}

impl Finding {
    /// The finding's name, for a notice or a calibration failure.
    pub fn name(&self) -> String {
        match self {
            Self::MissingRecords => "request records missing".into(),
            Self::ExtraRequests(count) => format!("{count} requests"),
            Self::ThinkingStripped => "thinking stripped".into(),
            Self::SystemChanged => "system prompt changed".into(),
            Self::ToolsChanged => "tools changed".into(),
            Self::ParamsChanged(field) => format!("{field} changed"),
            Self::MessagesChanged(Some(index)) => format!("message {index} changed"),
            Self::MessagesChanged(None) => "messages changed".into(),
            Self::ContextLine(kind) => format!("{kind} line added"),
            Self::DateRolled => "date turned".into(),
            Self::CredentialLabel => "credential label".into(),
        }
    }
}

/// What a step's audit asks of the transport (CT §12.4), worst last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    Clean,
    /// The response stands; a drift notice once per binary and kind.
    Notice,
    /// The response stands, with a notice, and the binary falls back to the
    /// debug-log audit for a while.
    DebugLog,
    /// The step goes again as it is, written for today; nothing about the
    /// binary changed.
    Retry,
    /// The conversation Claude Code sent wasn't Quip's: calibrate again and
    /// retry the step once.
    Recalibrate,
    /// A purity failure: the binary is blocked.
    Block,
}

/// A step's audit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditReport {
    pub findings: Vec<Finding>,
    pub requests: usize,
    /// The route's credential labels, for `quip provider show claude`.
    pub credentials: Vec<String>,
    /// What it read: Claude Code's request records or its debug log.
    pub source: Audit,
}

impl AuditReport {
    pub fn verdict(&self) -> Verdict {
        self.findings
            .iter()
            .map(|finding| match finding {
                Finding::MissingRecords => Verdict::DebugLog,
                Finding::ExtraRequests(_)
                | Finding::ThinkingStripped
                | Finding::CredentialLabel => Verdict::Notice,
                Finding::SystemChanged
                | Finding::ToolsChanged
                | Finding::ParamsChanged("model") => Verdict::Block,
                Finding::DateRolled => Verdict::Retry,
                Finding::ParamsChanged(_)
                | Finding::MessagesChanged(_)
                | Finding::ContextLine(_) => Verdict::Recalibrate,
            })
            .max()
            .unwrap_or(Verdict::Clean)
    }

    pub fn thinking_stripped(&self) -> bool {
        self.findings.contains(&Finding::ThinkingStripped)
    }

    /// The findings that fail a calibration round: all but the credential
    /// label.
    pub fn failures(&self) -> Vec<String> {
        self.findings
            .iter()
            .filter(|finding| **finding != Finding::CredentialLabel)
            .map(Finding::name)
            .collect()
    }
}

/// The tools a request's shape records, as JavaScript holds them. A step
/// whose MCP server lists none, as for a chat saved with `--no-tools`,
/// sends a request without tools, and a shape without the key, or with
/// `null`, records that no tools were sent rather than changed ones.
fn recorded_tools(shape: &Value) -> Value {
    match shape.get("tools") {
        None | Some(Value::Null) => Value::Array(Vec::new()),
        Some(tools) => js_normalized(tools),
    }
}

/// Keep the exact comparison. A diagnostic only names the first differing
/// field, never a tool name or any part of the definition.
fn tool_difference(sent: &Value, expected: &Value) -> Option<&'static str> {
    let (Some(sent), Some(expected)) = (sent.as_array(), expected.as_array()) else {
        return Some("tool list format");
    };
    if sent.len() != expected.len() {
        return Some("tool count");
    }
    let (sent, expected) = sent.iter().zip(expected).find(|(a, b)| a != b)?;
    Some(if sent.get("name") != expected.get("name") {
        "tool name or order"
    } else if sent.get("description") != expected.get("description") {
        "tool description"
    } else if sent.get("input_schema") != expected.get("input_schema") {
        "tool input schema"
    } else {
        "other tool fields"
    })
}

/// Audits `records` against `expected`, today.
pub fn audit(records: &Records, expected: &Expectations) -> AuditReport {
    audit_on(
        records,
        expected,
        &super::context::utc_date(crate::wire::common::now_ms()),
    )
}

/// Audits `records` against `expected` on the UTC date `today`.
pub fn audit_on(records: &Records, expected: &Expectations, today: &str) -> AuditReport {
    let mut findings = Vec::new();
    let requests = records.requests.len();
    // Put the reason for blocking before notices like "2 requests". The
    // gate reports the first failure to the user.
    let check = records.check_requests(expected);
    if check.system_changed {
        findings.push(Finding::SystemChanged);
    }
    if check.tool_change.is_some() {
        findings.push(Finding::ToolsChanged);
    }
    if check.model_changed {
        findings.push(Finding::ParamsChanged("model"));
    }
    for object in &records.attachments {
        if let Some(kind) = object["type"].as_str()
            && super::context::PINNED_KINDS.contains(&kind)
        {
            let rolled = kind == "date"
                && object["date"].as_str().is_some_and(|date| {
                    date == today && expected.date.as_deref().is_some_and(|pinned| pinned < date)
                });
            findings.push(if rolled {
                Finding::DateRolled
            } else {
                Finding::ContextLine(kind.to_owned())
            });
        }
    }
    if records.thinking_stripped() {
        findings.push(Finding::ThinkingStripped);
    }
    let Some(first) = records.requests.first() else {
        findings.push(Finding::MissingRecords);
        return AuditReport {
            findings,
            requests,
            credentials: records.credentials.clone(),
            source: Audit::Records,
        };
    };
    if requests > 1 {
        findings.push(Finding::ExtraRequests(requests));
    }
    if check.missing_shape {
        findings.push(Finding::MissingRecords);
    }
    let params = &first.params;
    if expected
        .max_tokens
        .is_some_and(|tokens| params["max_tokens"].as_u64() != Some(tokens))
    {
        findings.push(Finding::ParamsChanged("max_tokens"));
    }
    let thinking = &params["thinking"];
    let type_differs = expected
        .thinking_type
        .as_deref()
        .is_some_and(|kind| thinking["type"].as_str() != Some(kind));
    let display_differs = expected
        .thinking_display
        .as_deref()
        .is_some_and(|display| thinking["display"].as_str() != Some(display));
    if type_differs || display_differs {
        findings.push(Finding::ParamsChanged("thinking"));
    }
    if expected
        .context_management
        .as_ref()
        .is_some_and(|edits| params["context_management"] != *edits)
    {
        findings.push(Finding::ParamsChanged("context_management"));
    }
    if let Some(index) = messages_differ(records, first, &expected.messages) {
        // The note Claude Code adds after the final message for its own
        // date line.
        let note = index == Some(expected.messages.len());
        if !(note && findings.contains(&Finding::DateRolled)) {
            findings.push(Finding::MessagesChanged(index));
        }
    }
    if let Some(credential) = &expected.credential
        && !records.credentials.is_empty()
        && !records.credentials.contains(credential)
    {
        findings.push(Finding::CredentialLabel);
    }
    AuditReport {
        findings,
        requests,
        credentials: records.credentials.clone(),
        source: Audit::Records,
    }
}

/// The texts of a block list, `cache_control` and the rest aside.
fn texts(blocks: &Value) -> Option<Vec<&str>> {
    blocks
        .as_array()?
        .iter()
        .map(|block| block["text"].as_str())
        .collect()
}

fn system_matches(system: &Value, expected: &Expectations) -> bool {
    let Some(texts) = texts(system) else {
        return false;
    };
    let mut wanted: Vec<&str> = Vec::new();
    let sent = match &expected.sdk_line {
        Some(line) => {
            wanted.push(line);
            &texts[..]
        }
        // Uncalibrated: the SDK line isn't known, so the first block is
        // taken on trust.
        None => texts.get(1..).unwrap_or_default(),
    };
    if !expected.system_prompt.is_empty() {
        wanted.push(&expected.system_prompt);
    }
    sent == wanted.as_slice()
}

/// The index of the first message the request's digests disagree with,
/// `Some(None)` when the request repeated an earlier one's, `None` when all
/// agree.
fn messages_differ(
    records: &Records,
    request: &RequestRecord,
    expected: &[Value],
) -> Option<Option<usize>> {
    if request.base.is_some() || request.keep != 0 {
        return Some(None);
    }
    for (index, message) in expected.iter().enumerate() {
        let Some(sent) = request.tail.get(index) else {
            return Some(Some(index));
        };
        let agrees = if message["role"] == "system" {
            records
                .blob(sent)
                .is_some_and(|blob| system_text(blob) == system_text(message))
        } else {
            digest(message) == *sent
        };
        if !agrees {
            return Some(Some(index));
        }
    }
    (request.tail.len() != expected.len()).then_some(Some(expected.len()))
}

/// A system message's text: its string, or its one text block's.
fn system_text(message: &Value) -> Option<&str> {
    if message["role"] != "system" {
        return None;
    }
    match &message["content"] {
        Value::String(text) => Some(text),
        Value::Array(blocks) if blocks.len() == 1 && blocks[0]["type"] == "text" => {
            blocks[0]["text"].as_str()
        }
        _ => None,
    }
}

/// Claude Code's digest of a message: the SHA-256 of `{role, content}`,
/// `cache_control` removed from the content's blocks, written with sorted
/// keys, no spaces and no ASCII escaping, numbers as JavaScript writes
/// them.
pub fn digest(message: &Value) -> String {
    let content = match &message["content"] {
        Value::Array(blocks) => Value::Array(
            blocks
                .iter()
                .map(|block| match block {
                    Value::Object(fields) => Value::Object(
                        fields
                            .iter()
                            .filter(|(name, _)| *name != "cache_control")
                            .map(|(name, value)| (name.clone(), value.clone()))
                            .collect(),
                    ),
                    other => other.clone(),
                })
                .collect(),
        ),
        other => other.clone(),
    };
    let mut fields = serde_json::Map::new();
    fields.insert("content".into(), content);
    fields.insert("role".into(), message["role"].clone());
    let mut text = String::new();
    canonical(&Value::Object(fields), &mut text);
    let hash = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in hash {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// `value` as `JSON.stringify` writes it with its keys sorted by UTF-16
/// code units.
fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&js_number(number)),
        Value::String(text) => out.push_str(&Value::String(text.clone()).to_string()),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            let mut names: Vec<&String> = fields.keys().collect();
            names.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
            out.push('{');
            for (index, name) in names.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(name.clone()).to_string());
                out.push(':');
                canonical(&fields[name], out);
            }
            out.push('}');
        }
    }
}

/// The largest integer every smaller one of which a double holds exactly.
const JS_EXACT: u64 = 1 << 53;

/// `value` as Claude Code holds it after `JSON.parse`, in the form
/// `serde_json` reads from what JavaScript writes: every number the double
/// nearest to it, as JavaScript prints that double, read back. An integer
/// beyond ±2^53 is rounded, and an integral float becomes an integer, so
/// `1.0` reads as `1` and `1765400000000000001` as `1765400000000000000`.
pub fn js_normalized(value: &Value) -> Value {
    match value {
        Value::Number(number) => Value::Number(js_value(number)),
        Value::Array(items) => Value::Array(items.iter().map(js_normalized).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), js_normalized(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn js_value(number: &serde_json::Number) -> serde_json::Number {
    if exact_integer(number) {
        return number.clone();
    }
    js_number(number).parse().unwrap_or_else(|_| number.clone())
}

/// Whether `number` is an integer a double holds exactly.
fn exact_integer(number: &serde_json::Number) -> bool {
    number.as_u64().is_some_and(|integer| integer <= JS_EXACT)
        || number
            .as_i64()
            .is_some_and(|integer| integer.unsigned_abs() <= JS_EXACT)
}

/// A number as JavaScript's `Number.prototype.toString` writes the double
/// nearest to it: an integral value without a fraction, exponents below
/// 1e-6 and from 1e21, and an integer beyond ±2^53 rounded.
fn js_number(number: &serde_json::Number) -> String {
    if exact_integer(number) {
        return number.to_string();
    }
    let Some(float) = number.as_f64() else {
        return number.to_string();
    };
    if !float.is_finite() {
        return "null".into();
    }
    if float == 0.0 {
        return "0".into();
    }
    let magnitude = float.abs();
    if (1e-6..1e21).contains(&magnitude) {
        let text = format!("{float}");
        return text.strip_suffix(".0").map_or(text.clone(), str::to_owned);
    }
    // Rust's `{:e}` writes the same shortest digits; JavaScript signs a
    // positive exponent.
    let text = format!("{float:e}");
    match text.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => {
            format!("{mantissa}e+{exponent}")
        }
        _ => text,
    }
}

/// The resends a debug log reports (CT §12.1's alternative): a finding per
/// hidden-resend line found.
pub fn scan_debug_log(log: &[u8]) -> AuditReport {
    let text = String::from_utf8_lossy(log);
    let mut findings = Vec::new();
    let stripped = text.contains(STRIP_LINE);
    let resent = text.contains(RESEND_LINE);
    if stripped {
        findings.push(Finding::ThinkingStripped);
    }
    let requests = 1 + usize::from(stripped) + usize::from(resent);
    if requests > 1 {
        findings.push(Finding::ExtraRequests(requests));
    }
    AuditReport {
        findings,
        requests,
        credentials: Vec::new(),
        source: Audit::DebugLog,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(value: Value) -> String {
        format!("{value}\n")
    }

    fn messages() -> Vec<Value> {
        vec![
            json!({"role": "user", "content": [{"type": "text", "text": "Zeit in Tōkyō?"}]}),
            json!({"role": "system", "content": "Conversation host: Quip."}),
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "t", "signature": "S"},
                {"type": "tool_use", "id": "toolu_1", "name": "get_time", "input": {"tz": "Asia/Tokyo", "n": 1.0, "e": 1e-7}},
            ]}),
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": [], "is_error": false},
            ]}),
        ]
    }

    fn tool() -> Value {
        json!({"name": "get_time", "description": "The time.", "input_schema": {"type": "object"}})
    }

    fn expectations() -> Expectations {
        Expectations {
            model: "claude-opus-5-5".into(),
            max_tokens: Some(32_000),
            thinking_type: Some("adaptive".into()),
            thinking_display: Some("summarized".into()),
            context_management: Some(
                json!({"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]}),
            ),
            sdk_line: Some("You are a Claude agent.".into()),
            system_prompt: "You are Quip.".into(),
            tools: vec![tool()],
            messages: messages(),
            credential: Some("key".into()),
            date: None,
        }
    }

    /// The lines Claude Code 2.1.341 appends for one clean request.
    fn clean() -> Vec<Value> {
        let messages = messages();
        let mut sent = messages.clone();
        // The request's copy carries cache_control, which the digests leave
        // out.
        sent[3]["content"][0]["cache_control"] = json!({"type": "ephemeral"});
        vec![
            json!({"type": "api-request-route", "provider": "unrecorded", "credential": "unrecorded"}),
            json!({"type": "attachment", "attachment": {"type": "session_context", "context": {}}}),
            json!({"type": "api-request-shape", "shapeHash": "H1", "shape": {
                "system": [{"type": "text", "text": "You are a Claude agent."}, {"type": "text", "text": "You are Quip."}],
                "tools": [tool()]}}),
            json!({"type": "api-request-blob", "hash": "B1", "message": messages[1]}),
            json!({"type": "api-request", "id": "r1", "querySource": "sdk", "shapeHash": "H1", "keep": 0,
                "params": {"model": "claude-opus-5-5", "max_tokens": 32000,
                    "thinking": {"type": "adaptive", "display": "summarized"},
                    "context_management": {"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]}},
                "tail": [digest(&sent[0]), "B1", digest(&sent[2]), digest(&sent[3])]}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": []}}),
            json!({"type": "api-request-route", "provider": "customEndpoint", "credential": "key"}),
        ]
    }

    fn file(written: &[Value], appended: &[Value]) -> Vec<u8> {
        written
            .iter()
            .chain(appended)
            .map(|value| line(value.clone()))
            .collect::<String>()
            .into_bytes()
    }

    fn report(appended: &[Value], expected: &Expectations) -> AuditReport {
        let written = [json!({"type": "user", "message": {"role": "user", "content": []}})];
        audit(&Records::parse(&file(&written, appended), 1), expected)
    }

    /// The digest is Claude Code's: sorted keys, compact, non-ASCII as is,
    /// integral floats without a fraction, small numbers with an exponent.
    #[test]
    fn digests_are_claude_codes() {
        let message = json!({"role": "user", "content": [{"type": "text", "text": "é", "cache_control": {"type": "ephemeral"}}]});
        let mut text = String::new();
        canonical(
            &json!({"b": [1.0, 2.5, 1e-7, 1e21, -0.0], "a": "é\n"}),
            &mut text,
        );
        assert_eq!(text, r#"{"a":"é\n","b":[1,2.5,1e-7,1e+21,0]}"#);
        let python_style = "{\"content\":[{\"text\":\"é\",\"type\":\"text\"}],\"role\":\"user\"}";
        let hash = Sha256::digest(python_style.as_bytes());
        let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(digest(&message), hex);
    }

    /// JavaScript holds every number as a double: an integer beyond ±2^53
    /// is rounded and printed as that double, an integral float has no
    /// fraction, and the digest is of what Claude Code holds.
    #[test]
    fn numbers_are_what_javascript_holds() {
        let cases = [
            (
                json!(9_007_199_254_740_992_u64),
                json!(9_007_199_254_740_992_u64),
            ),
            (
                json!(9_007_199_254_740_993_u64),
                json!(9_007_199_254_740_992_u64),
            ),
            (
                json!(1_765_400_000_000_000_001_u64),
                json!(1_765_400_000_000_000_000_u64),
            ),
            (
                json!(1_152_921_504_606_846_976_u64),
                json!(1_152_921_504_606_847_000_u64),
            ),
            (
                json!(-9_007_199_254_740_993_i64),
                json!(-9_007_199_254_740_992_i64),
            ),
            (json!(u64::MAX), json!(18_446_744_073_709_552_000.0)),
            (json!(0.0), json!(0)),
            (json!(-0.0), json!(0)),
            (json!(1.0), json!(1)),
            (json!(0.1), json!(0.1)),
            (json!(1e21), json!(1e21)),
        ];
        for (number, held) in cases {
            assert_eq!(js_normalized(&number), held, "{number}");
        }
        let mut text = String::new();
        canonical(
            &json!([
                1_765_400_000_000_000_001_u64,
                1_152_921_504_606_846_976_u64,
                u64::MAX
            ]),
            &mut text,
        );
        assert_eq!(
            text,
            "[1765400000000000000,1152921504606847000,18446744073709552000]"
        );
        let sent = json!({"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1",
            "name": "since", "input": {"since_ns": 1_765_400_000_000_000_001_u64, "scale": 1.0}}]});
        let held = json!({"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1",
            "name": "since", "input": {"since_ns": 1_765_400_000_000_000_000_u64, "scale": 1}}]});
        assert_eq!(js_normalized(&sent), held);
        assert_eq!(digest(&sent), digest(&held));
        // `JSON.stringify` of the message node parses, sorted.
        let javascript = r#"{"content":[{"id":"toolu_1","input":{"scale":1,"since_ns":1765400000000000000},"name":"since","type":"tool_use"}],"role":"assistant"}"#;
        let hash = Sha256::digest(javascript.as_bytes());
        let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(digest(&sent), hex);
    }

    /// A tool schema with an integral float, as schemars writes `minimum`
    /// for unsigned fields, or an integer beyond 2^53: Claude Code sends
    /// them as JavaScript holds them, which is no changed tool.
    #[test]
    fn tool_schemas_compare_as_javascript_holds_them() {
        let mut expected = expectations();
        expected.tools[0]["input_schema"] =
            json!({"type": "object", "properties": {"n": {"minimum": 0.0, "maximum": u64::MAX}}});
        let mut lines = clean();
        lines[2]["shape"]["tools"][0]["input_schema"] = serde_json::from_str(
            r#"{"type":"object","properties":{"n":{"minimum":0,"maximum":18446744073709552000}}}"#,
        )
        .unwrap();
        assert_eq!(report(&lines, &expected).findings, []);
    }

    /// A step without tools, as for a chat saved with `--no-tools`: a shape
    /// that leaves the tools out, or records them as `null` or `[]`, sent
    /// the tools expected, and one that names a tool did not.
    #[test]
    fn a_shape_without_tools_matches_a_step_without_tools() {
        let mut expected = expectations();
        expected.tools.clear();
        for tools in [None, Some(Value::Null), Some(json!([]))] {
            let mut lines = clean();
            let shape = lines[2]["shape"].as_object_mut().unwrap();
            shape.remove("tools");
            if let Some(tools) = tools.clone() {
                shape.insert("tools".into(), tools);
            }
            assert_eq!(report(&lines, &expected).findings, [], "{tools:?}");
        }
        assert_eq!(
            report(&clean(), &expected).findings,
            [Finding::ToolsChanged]
        );
        let mut lines = clean();
        lines[2]["shape"].as_object_mut().unwrap().remove("tools");
        assert_eq!(
            report(&lines, &expectations()).findings,
            [Finding::ToolsChanged]
        );
    }

    #[test]
    fn a_clean_step_has_no_findings() {
        let report = report(&clean(), &expectations());
        assert_eq!(report.findings, []);
        assert_eq!(report.verdict(), Verdict::Clean);
        assert_eq!(report.requests, 1);
        assert_eq!(report.credentials, ["key"]);
    }

    /// 2.1.340 wrote `params` as a JSON string.
    #[test]
    fn params_as_a_string_are_read() {
        let mut lines = clean();
        lines[4]["params"] = Value::String(lines[4]["params"].to_string());
        assert_eq!(report(&lines, &expectations()).findings, []);
    }

    #[test]
    fn a_hidden_strip_and_resend_is_a_notice() {
        let mut lines = clean();
        lines.push(json!({"type": "attachment", "attachment": {"type": "thinking_stripped", "scope": "all"}}));
        lines.push(
            json!({"type": "api-request", "id": "r2", "base": "r1", "keep": 2, "shapeHash": "H1",
            "params": lines[4]["params"].clone(), "tail": ["X", "Y"]}),
        );
        let report = report(&lines, &expectations());
        assert_eq!(
            report.findings,
            [Finding::ThinkingStripped, Finding::ExtraRequests(2)]
        );
        assert!(report.thinking_stripped());
        assert_eq!(report.verdict(), Verdict::Notice);
    }

    #[test]
    fn every_resend_keeps_the_model_system_and_tools() {
        let mut lines = clean();
        let mut resend = lines[4].clone();
        resend["id"] = json!("r2");
        resend["base"] = json!("r1");
        resend["keep"] = json!(4);
        resend["tail"] = json!([]);
        resend["params"]["betas"] = json!([]);
        lines.push(resend.clone());
        // A dropped beta and the same shape reference are expected.
        assert_eq!(
            report(&lines, &expectations()).findings,
            [Finding::ExtraRequests(2)]
        );

        // The last request may be clean again. Audit the middle one too.
        let second = lines.len() - 1;
        resend["id"] = json!("r3");
        lines.push(resend);
        let check = |lines: &[Value], change: Finding| {
            let result = report(lines, &expectations());
            assert_eq!(result.verdict(), Verdict::Block);
            assert_eq!(result.findings, [change, Finding::ExtraRequests(3)]);
        };
        let mut model = lines.clone();
        model[second]["params"]["model"] = json!("other");
        check(&model, Finding::ParamsChanged("model"));

        lines[second]["shapeHash"] = json!("H2");
        assert_eq!(report(&lines, &expectations()).verdict(), Verdict::DebugLog);
        let mut shape = lines[2].clone();
        shape["shapeHash"] = json!("H2");
        lines.push(shape);
        assert_eq!(
            report(&lines, &expectations()).findings,
            [Finding::ExtraRequests(3)]
        );

        let mut system = lines.clone();
        system.last_mut().unwrap()["shape"]["system"][1]["text"] = json!("other");
        check(&system, Finding::SystemChanged);
        lines.last_mut().unwrap()["shape"]["tools"][0]["input_schema"]["type"] = json!("string");
        check(&lines, Finding::ToolsChanged);
    }

    #[test]
    fn tool_change_labels_do_not_include_definition_text() {
        let expected = json!([tool()]);
        for (field, label) in [
            ("name", "tool name or order"),
            ("description", "tool description"),
            ("input_schema", "tool input schema"),
            ("extra", "other tool fields"),
        ] {
            let mut sent = expected.clone();
            sent[0][field] = json!("private");
            assert_eq!(tool_difference(&sent, &expected), Some(label));
        }
        assert_eq!(tool_difference(&json!([]), &expected), Some("tool count"));
        assert_eq!(
            tool_difference(&json!({}), &expected),
            Some("tool list format")
        );
    }

    #[test]
    fn a_changed_system_or_tools_blocks() {
        let mut expected = expectations();
        expected.system_prompt = "You are someone else.".into();
        let report = report(&clean(), &expected);
        assert_eq!(report.findings, [Finding::SystemChanged]);
        assert_eq!(report.verdict(), Verdict::Block);
        let mut expected = expectations();
        expected.tools[0]["description"] = json!("Other.");
        assert_eq!(
            super::tests::report(&clean(), &expected).findings,
            [Finding::ToolsChanged]
        );
        let mut expected = expectations();
        expected.model = "claude-sonnet-5".into();
        let report = super::tests::report(&clean(), &expected);
        assert_eq!(report.findings, [Finding::ParamsChanged("model")]);
        assert_eq!(report.verdict(), Verdict::Block);
    }

    /// A message that isn't Quip's, an extra message at the end, a pinned
    /// text that differs, or Claude Code's own context line: calibrate again.
    #[test]
    fn a_changed_conversation_recalibrates() {
        let mut expected = expectations();
        expected.messages[2]["content"][1]["input"]["tz"] = json!("Europe/Paris");
        let report = report(&clean(), &expected);
        assert_eq!(report.findings, [Finding::MessagesChanged(Some(2))]);
        assert_eq!(report.verdict(), Verdict::Recalibrate);

        let mut expected = expectations();
        expected.messages[1]["content"] = json!("Conversation host: someone.");
        assert_eq!(
            super::tests::report(&clean(), &expected).findings,
            [Finding::MessagesChanged(Some(1))]
        );

        let mut lines = clean();
        lines[4]["tail"]
            .as_array_mut()
            .unwrap()
            .push(json!("TRAILING-NOTICE"));
        lines.insert(1, json!({"type": "attachment", "attachment": {"type": "date", "date": "2026-12-12", "changed": true}}));
        let report = super::tests::report(&lines, &expectations());
        assert_eq!(
            report.findings,
            [
                Finding::ContextLine("date".into()),
                Finding::MessagesChanged(Some(4))
            ]
        );

        let mut expected = expectations();
        expected.max_tokens = Some(1_000);
        let report = super::tests::report(&clean(), &expected);
        assert_eq!(report.findings, [Finding::ParamsChanged("max_tokens")]);
        assert_eq!(report.verdict(), Verdict::Recalibrate);
    }

    /// Claude Code's date line for today, where the step pinned yesterday:
    /// the date turned while the step ran, so the step is retried, with its
    /// note after the final message; any other date line is a changed
    /// conversation.
    #[test]
    fn a_date_that_turned_during_the_step_is_a_retry() {
        let mut expected = expectations();
        expected.date = Some("2026-12-11".into());
        let mut lines = clean();
        lines[4]["tail"]
            .as_array_mut()
            .unwrap()
            .push(json!("DATE-NOTE"));
        lines.insert(
            1,
            json!({"type": "attachment", "attachment": {"type": "date", "date": "2026-12-12"}}),
        );
        let file = file(
            &[json!({"type": "user", "message": {"role": "user", "content": []}})],
            &lines,
        );
        let records = Records::parse(&file, 1);
        let report = audit_on(&records, &expected, "2026-12-12");
        assert_eq!(report.findings, [Finding::DateRolled]);
        assert_eq!(report.verdict(), Verdict::Retry);
        // Not today's date, or not later than the pinned one: Claude Code
        // computes another date than Quip, which calibration must catch.
        for (today, pinned) in [("2026-12-11", "2026-12-11"), ("2026-12-12", "2026-12-12")] {
            expected.date = Some(pinned.into());
            let report = audit_on(&records, &expected, today);
            assert_eq!(
                report.findings,
                [
                    Finding::ContextLine("date".into()),
                    Finding::MessagesChanged(Some(4))
                ],
                "{today} {pinned}"
            );
            assert_eq!(report.verdict(), Verdict::Recalibrate);
        }
        // Another change beside it still recalibrates.
        expected.date = Some("2026-12-11".into());
        expected.messages[2]["content"][1]["input"]["tz"] = json!("Europe/Paris");
        let report = audit_on(&records, &expected, "2026-12-12");
        assert_eq!(
            report.findings,
            [Finding::DateRolled, Finding::MessagesChanged(Some(2))]
        );
        assert_eq!(report.verdict(), Verdict::Recalibrate);
    }

    #[test]
    fn missing_records_fall_back_to_the_debug_log() {
        let lines: Vec<Value> = clean()
            .into_iter()
            .filter(|line| line["type"] != "api-request")
            .collect();
        let report = report(&lines, &expectations());
        assert_eq!(report.findings, [Finding::MissingRecords]);
        assert_eq!(report.verdict(), Verdict::DebugLog);
    }

    #[test]
    fn another_credential_label_is_a_notice() {
        let mut expected = expectations();
        expected.credential = Some("token".into());
        let report = report(&clean(), &expected);
        assert_eq!(report.findings, [Finding::CredentialLabel]);
        assert_eq!(report.verdict(), Verdict::Notice);
        assert!(report.failures().is_empty());
    }

    /// Uncalibrated, the first system block is taken on trust.
    #[test]
    fn without_the_sdk_line_the_rest_of_the_system_is_checked() {
        let mut expected = expectations();
        expected.sdk_line = None;
        assert_eq!(report(&clean(), &expected).findings, []);
        expected.system_prompt = "Other.".into();
        assert_eq!(
            report(&clean(), &expected).findings,
            [Finding::SystemChanged]
        );
    }

    #[test]
    fn the_debug_log_reports_resends_only() {
        let log = b"[thinking] server rejected a thinking block; stripping all thinking blocks and retrying.\n";
        let report = scan_debug_log(log);
        assert_eq!(
            report.findings,
            [Finding::ThinkingStripped, Finding::ExtraRequests(2)]
        );
        let log = b"HTTP 400 that no earlier recovery took; sending the request again without the thinking-token-count-2026-05-13 beta\n";
        assert_eq!(scan_debug_log(log).findings, [Finding::ExtraRequests(2)]);
        assert_eq!(scan_debug_log(b"nothing\n").findings, []);
    }

    #[test]
    fn debug_shows_counts_only() {
        let records = Records::parse(&file(&[], &clean()), 0);
        let shown = format!("{records:?}");
        assert!(!shown.contains("Quip"), "{shown}");
        assert!(!shown.contains("Tōkyō"), "{shown}");
    }
}
