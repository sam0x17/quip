//! `quip deliver`: hand one message from outside Quip, such as a Gent host,
//! to one chat as external mail.
//!
//! Every argument is checked before the daemon is contacted, so a bad
//! argument changes nothing. The body comes from stdin. The command prints
//! exactly one JSON line on stdout, the receipt or the error, and exits with
//! the code the error names. A resend with the same message ID and the same
//! content is safe at any time: the daemon answers with the original
//! receipt and does not wake the chat again.

use crate::exit::{CliExit, ExitCode};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::{
    ClientAction, EXTERNAL_BODY_BYTES, ErrorCode, ExternalMailOutcome, ExternalMailReceipt,
    ExternalMailRefusal, ExternalMailRequest, MailId, ServerResult, SessionId, check_external_body,
    check_external_label,
};
use serde_json::json;
use std::{
    io::{IsTerminal, Read},
    time::{Duration, Instant},
};

const AFTER_HELP: &str = "\
The message body is read from stdin: UTF-8, at most 65536 bytes, no NUL
bytes, and not blank. The sender label is shown to the chat as given and is
never taken for the user; it is 1 to 128 bytes of printable text with no
surrounding spaces and none of \" < > & \\ `.

The chat's daemon is the one for this invocation's state directory: choose
another with --state-dir and --config-dir, or QUIP_HOME and
QUIP_CONFIG_HOME. Ephemeral chats cannot receive external mail.

A resend with the same --session and --message-id and the same label, body
and --expects-reply returns the original receipt with \"duplicate\": true and
does not wake the chat again; any other content under that message ID is
refused with the code conflict.

Prints one JSON line on stdout:
  {\"ok\":true,\"duplicate\":false,\"session_id\":\"...\",\"message_id\":\"...\",
   \"mail_id\":\"...\",\"disposition\":\"started_turn\",\"reason\":null,
   \"run_id\":\"...\",\"deferred_until\":null,\"accepted_at\":1765400000000,
   \"text\":\"...\"}
  {\"ok\":false,\"error\":{\"code\":\"session_not_found\",\"message\":\"...\"}}
disposition is started_turn, queued or held; a held message names its
reason, such as {\"kind\":\"engine_stopped\"}.

Exit status:
  0  accepted, or a resend of an accepted message
  2  invalid_arguments or invalid_body
  3  refused: conflict, archived, cancelled, not_deliverable, mailbox_full,
     daemon_outdated or refused
  7  session_not_found
  8  daemon_unreachable: no daemon answered within 20 seconds
  1  internal";

/// Deliver a message from outside Quip to a chat as external mail.
#[derive(clap::Args, Debug)]
#[command(after_help = AFTER_HELP)]
pub(crate) struct DeliverArgs {
    /// The chat to deliver to.
    #[arg(long, value_name = "UUID")]
    session: Option<String>,
    /// The sender's label, such as gent:alice.
    #[arg(long, value_name = "LABEL")]
    from: Option<String>,
    /// The sender's ID for this message; resending it does not deliver it twice.
    #[arg(long, value_name = "UUID")]
    message_id: Option<String>,
    /// The sender expects a reply through its own service.
    #[arg(long)]
    expects_reply: bool,
}

/// How long a missing socket may take to appear, as while a daemon starts.
const SOCKET_WAIT: Duration = Duration::from_secs(2);
/// How long a daemon that is restarting, busy or outdated may take to answer.
const ANSWER_WAIT: Duration = Duration::from_secs(20);
const RETRY: Duration = Duration::from_millis(250);

/// Why the message was not delivered: a stable code and its exit status.
struct Failure {
    code: &'static str,
    exit: ExitCode,
    message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        let exit = match code {
            "invalid_arguments" | "invalid_body" => ExitCode::Usage,
            "conflict" | "archived" | "cancelled" | "not_deliverable" | "mailbox_full"
            | "daemon_outdated" | "refused" => ExitCode::Blocked,
            "session_not_found" => ExitCode::NotFound,
            "daemon_unreachable" => ExitCode::Unreachable,
            _ => ExitCode::Error,
        };
        Self {
            code,
            exit,
            message: message.into(),
        }
    }
}

pub(crate) async fn run(
    paths: &RuntimePaths,
    arguments: DeliverArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let outcome = match request(arguments) {
        Ok(request) => deliver(paths, request).await,
        Err(failure) => Err(failure),
    };
    match outcome {
        Ok(receipt) => {
            println!("{}", success(&receipt));
            Ok(())
        }
        Err(failure) => {
            println!(
                "{}",
                json!({"ok": false, "error": {"code": failure.code, "message": failure.message}})
            );
            Err(Box::new(CliExit::new(failure.exit, failure.message)))
        }
    }
}

fn success(receipt: &ExternalMailReceipt) -> serde_json::Value {
    json!({
        "ok": true,
        "duplicate": receipt.duplicate,
        "session_id": receipt.session_id,
        "message_id": receipt.message_id,
        "mail_id": receipt.mail_id,
        "disposition": receipt.disposition.as_str(),
        "reason": receipt.reason,
        "run_id": receipt.run_id,
        "deferred_until": receipt.deferred_until,
        "accepted_at": receipt.accepted_at,
        "text": receipt.text,
    })
}

/// The request the arguments and stdin give, checked as the daemon checks
/// it. Stdin is read only once the arguments pass.
fn request(arguments: DeliverArgs) -> Result<ExternalMailRequest, Failure> {
    let invalid = |message: String| Failure::new("invalid_arguments", message);
    let MailId(session) =
        uuid_argument("--session", arguments.session.as_deref()).map_err(invalid)?;
    let MailId(message_id) =
        uuid_argument("--message-id", arguments.message_id.as_deref()).map_err(invalid)?;
    if message_id.is_nil() {
        return Err(invalid("--message-id must not be the nil UUID".into()));
    }
    let sender = arguments
        .from
        .ok_or_else(|| invalid("--from LABEL is required".into()))?;
    check_external_label(&sender).map_err(|error| invalid(format!("--from: {error}")))?;
    let body = read_body(std::io::stdin())?;
    Ok(ExternalMailRequest {
        session_id: SessionId(session),
        sender,
        message_id,
        expects_reply: arguments.expects_reply,
        body,
    })
}

/// A UUID argument in its canonical hyphenated form, wrapped in an ID type
/// so this crate need not name the UUID crate.
fn uuid_argument(flag: &str, value: Option<&str>) -> Result<MailId, String> {
    let value = value.ok_or_else(|| format!("{flag} UUID is required"))?;
    match value.parse::<MailId>() {
        Ok(id) if id.0.hyphenated().to_string() == value.to_ascii_lowercase() => Ok(id),
        _ => Err(format!(
            "{flag} must be a UUID such as 0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f"
        )),
    }
}

fn read_body(stdin: std::io::Stdin) -> Result<String, Failure> {
    if stdin.is_terminal() {
        return Err(Failure::new(
            "invalid_arguments",
            "pipe the message body on stdin; quip deliver does not read it from a terminal",
        ));
    }
    let mut bytes = Vec::new();
    stdin
        .lock()
        .take(EXTERNAL_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| Failure::new("invalid_body", format!("stdin: {error}")))?;
    if bytes.len() > EXTERNAL_BODY_BYTES {
        return Err(Failure::new(
            "invalid_body",
            format!("the message body is over {EXTERNAL_BODY_BYTES} bytes"),
        ));
    }
    let body = String::from_utf8(bytes)
        .map_err(|_| Failure::new("invalid_body", "the message body is not UTF-8"))?;
    check_external_body(&body).map_err(|error| Failure::new("invalid_body", error.to_string()))?;
    Ok(body)
}

/// Send the request until the daemon answers, within the bounded waits. A
/// resend is safe, so a connection that drops after sending is retried.
async fn deliver(
    paths: &RuntimePaths,
    request: ExternalMailRequest,
) -> Result<ExternalMailReceipt, Failure> {
    let start = Instant::now();
    loop {
        let error = match attempt(paths, &request).await {
            Ok(result) => return answer(result),
            Err(error) => error,
        };
        let waited = start.elapsed();
        let retry = match retry_kind(&error) {
            Retry::Socket => waited < SOCKET_WAIT,
            Retry::Answer | Retry::Outdated => waited < ANSWER_WAIT,
            Retry::Never => false,
        };
        if !retry {
            return Err(failure(paths, error));
        }
        tokio::time::sleep(RETRY).await;
    }
}

async fn attempt(
    paths: &RuntimePaths,
    request: &ExternalMailRequest,
) -> quip_runtime::Result<ServerResult> {
    let mut client = Client::connect(paths).await?;
    client
        .request(ClientAction::DeliverExternalMail(Box::new(request.clone())))
        .await
}

fn answer(result: ServerResult) -> Result<ExternalMailReceipt, Failure> {
    let ServerResult::ExternalMail(outcome) = result else {
        return Err(Failure::new(
            "internal",
            "the daemon returned the wrong response to external mail",
        ));
    };
    match *outcome {
        ExternalMailOutcome::Accepted(receipt) => Ok(receipt),
        ExternalMailOutcome::Refused { refusal, message } => {
            Err(Failure::new(refusal_code(refusal), message))
        }
        ExternalMailOutcome::Unknown => Err(Failure::new(
            "refused",
            "the daemon gave an answer this client cannot read",
        )),
    }
}

fn refusal_code(refusal: ExternalMailRefusal) -> &'static str {
    match refusal {
        ExternalMailRefusal::NotFound => "session_not_found",
        ExternalMailRefusal::Conflict => "conflict",
        ExternalMailRefusal::Archived => "archived",
        ExternalMailRefusal::Cancelled => "cancelled",
        ExternalMailRefusal::NotDeliverable => "not_deliverable",
        ExternalMailRefusal::MailboxFull => "mailbox_full",
        ExternalMailRefusal::Invalid => "invalid_arguments",
        ExternalMailRefusal::Unknown => "refused",
    }
}

enum Retry {
    /// No socket yet: a daemon may be starting.
    Socket,
    /// The daemon is restarting, shutting down or dropped the connection.
    Answer,
    /// The daemon cannot read the request: it may be about to restart into
    /// the version this client is.
    Outdated,
    Never,
}

fn retry_kind(error: &RuntimeError) -> Retry {
    match error {
        RuntimeError::Io(error) => match error.kind() {
            std::io::ErrorKind::NotFound => Retry::Socket,
            std::io::ErrorKind::PermissionDenied => Retry::Never,
            _ => Retry::Answer,
        },
        RuntimeError::WorkerStopped => Retry::Answer,
        RuntimeError::Remote(error) if error.code == ErrorCode::Busy => Retry::Answer,
        RuntimeError::Remote(error) if outdated(error) => Retry::Outdated,
        _ => Retry::Never,
    }
}

/// Whether the daemon is older than this client: it speaks another protocol
/// or cannot read the action.
fn outdated(error: &quip_types::ProtocolError) -> bool {
    error.code == ErrorCode::VersionMismatch
        || (error.code == ErrorCode::InvalidRequest
            && error.message.contains("cannot read this request"))
}

fn failure(paths: &RuntimePaths, error: RuntimeError) -> Failure {
    match &error {
        RuntimeError::Remote(remote) if outdated(remote) => Failure::new(
            "daemon_outdated",
            format!(
                "the daemon is older than this client and cannot accept external mail; \
                 run `quip restart` ({})",
                remote.message
            ),
        ),
        RuntimeError::Remote(remote) => match remote.code {
            ErrorCode::NotFound => Failure::new("session_not_found", remote.message.clone()),
            ErrorCode::Conflict => Failure::new("conflict", remote.message.clone()),
            ErrorCode::InvalidRequest => Failure::new("invalid_arguments", remote.message.clone()),
            ErrorCode::Busy => Failure::new("daemon_unreachable", remote.message.clone()),
            _ => Failure::new("internal", remote.message.clone()),
        },
        RuntimeError::Io(io) if io.kind() != std::io::ErrorKind::PermissionDenied => {
            let message = crate::exit::connect_error(paths, error).to_string();
            Failure::new("daemon_unreachable", message)
        }
        _ => Failure::new("internal", error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_exits_with_the_documented_status() {
        let cases = [
            ("invalid_arguments", 2),
            ("invalid_body", 2),
            ("conflict", 3),
            ("archived", 3),
            ("cancelled", 3),
            ("not_deliverable", 3),
            ("mailbox_full", 3),
            ("daemon_outdated", 3),
            ("refused", 3),
            ("session_not_found", 7),
            ("daemon_unreachable", 8),
            ("internal", 1),
        ];
        for (code, status) in cases {
            assert_eq!(Failure::new(code, "").exit.code(), status, "{code}");
        }
        for refusal in [
            ExternalMailRefusal::NotFound,
            ExternalMailRefusal::Conflict,
            ExternalMailRefusal::Archived,
            ExternalMailRefusal::Cancelled,
            ExternalMailRefusal::NotDeliverable,
            ExternalMailRefusal::MailboxFull,
            ExternalMailRefusal::Invalid,
            ExternalMailRefusal::Unknown,
        ] {
            let code = refusal_code(refusal);
            assert!(cases.iter().any(|(known, _)| *known == code), "{code}");
        }
    }

    #[test]
    fn only_canonical_uuids_are_accepted() {
        let id = "0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f";
        assert!(uuid_argument("--session", Some(id)).is_ok());
        assert!(uuid_argument("--session", Some(&id.to_uppercase())).is_ok());
        for bad in [
            "",
            "0193f1c27a4b7c3d9e8f0a1b2c3d4e5f",
            "{0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f}",
            "urn:uuid:0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f",
            "0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5",
            "chat",
        ] {
            assert!(uuid_argument("--session", Some(bad)).is_err(), "{bad:?}");
        }
        assert_eq!(
            uuid_argument("--message-id", None).unwrap_err(),
            "--message-id UUID is required"
        );
    }

    #[test]
    fn outdated_daemons_are_named() {
        let unread = quip_types::ProtocolError::new(
            ErrorCode::InvalidRequest,
            "the daemon cannot read this request (unknown variant); if Quip was updated, run \
             `quip restart` so the daemon matches this client",
        );
        assert!(matches!(
            retry_kind(&RuntimeError::Remote(unread)),
            Retry::Outdated
        ));
        let other = quip_types::ProtocolError::new(ErrorCode::InvalidRequest, "other");
        assert!(matches!(
            retry_kind(&RuntimeError::Remote(other)),
            Retry::Never
        ));
        let busy = quip_types::ProtocolError::new(ErrorCode::Busy, "closing");
        assert!(matches!(
            retry_kind(&RuntimeError::Remote(busy)),
            Retry::Answer
        ));
    }
}
