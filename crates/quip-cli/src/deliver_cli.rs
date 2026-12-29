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
use quip_runtime::{
    Client, RuntimeError, RuntimePaths,
    daemon_state::{self, Backoff, DaemonTransition},
};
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
surrounding spaces, no white space but the plain space, no control, format
or invisible characters, and none of \" < > & \\ `. UUIDs are hyphenated,
in either case; receipts give them in lower case.

The chat's daemon is the one for this invocation's state directory: choose
another with --state-dir and --config-dir, or QUIP_HOME and
QUIP_CONFIG_HOME. Ephemeral chats cannot receive external mail.

A resend with the same --session and --message-id and the same label, body
and --expects-reply returns the original receipt with \"duplicate\": true and
does not wake the chat again; state says where the message stands now. Any
other content under that message ID is refused with the code conflict.
Only the first acceptance sets --scheduled-wake. Retries cannot change it.

Prints one JSON line on stdout:
  {\"ok\":true,\"duplicate\":false,\"session_id\":\"...\",\"message_id\":\"...\",
   \"mail_id\":\"...\",\"disposition\":\"started_turn\",\"reason\":null,
   \"run_id\":\"...\",\"deferred_until\":null,\"accepted_at\":1765400000000,
   \"state\":{\"kind\":\"staged\"},\"text\":\"...\"}
  {\"ok\":false,\"error\":{\"code\":\"session_not_found\",\"retryable\":false,
   \"message\":\"...\"}}
disposition is started_turn, queued or held; a held message names its
reason, such as {\"kind\":\"engine_stopped\"}. A started_turn message with no
run_id stays pending until its turn can start: once the limit on running
turns or a busy directory allows, or, in a chat whose directory is gone or
whose environment snapshot cannot be used, once the user fixes that. text
and reason are for the local host and may name local details; do not relay
them. Decide whether to send again by the error's code or retryable, not by
the exit status alone.

While no daemon answers, quip deliver waits as long as the user service says
it is updating (up to 150 seconds), restarting (150) or starting (90) the
daemon. A Mac verifying migrated models gets up to 10 extra minutes.
Without a service it waits 2 seconds for a socket to appear, or 20
once a daemon was seen during the command. A daemon that is busy, older than
this client, or accepts the connection without answering gets 20 seconds.

Exit status:
  0  accepted, or a resend of an accepted message
  1  internal (retryable: a resend is safe)
  2  invalid_arguments or invalid_body
  3  refused: conflict, archived (also a deleted chat), cancelled,
     not_deliverable or refused; also mailbox_full and daemon_outdated,
     which are retryable
  7  session_not_found
  8  daemon_unreachable (retryable)";

/// The usage line, whatever the executable is called, so a host can probe
/// for this command by its help.
const USAGE: &str = "quip deliver --session <UUID> --from <LABEL> --message-id <UUID> \
    [--expects-reply] [--scheduled-wake] < BODY";

/// Deliver a message from outside Quip to a chat as external mail.
#[derive(clap::Args, Debug)]
#[command(after_help = AFTER_HELP, override_usage = USAGE)]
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
    /// For trusted local adapters only. Deliver a scheduled wake as promptly
    /// as user input while keeping external mail permissions. Never infer this
    /// flag from the sender label or message body.
    #[arg(long)]
    scheduled_wake: bool,
    /// The global terminal option, which this command ignores; declared here
    /// with the global one's type only to keep it out of this command's help.
    #[arg(long = "tui-mode", id = "tui_mode", hide = true, value_enum)]
    _tui_mode: Option<crate::TuiMode>,
}

/// How long a missing socket may take to appear when no daemon was seen
/// during the command and no user service starts one.
const SOCKET_WAIT: Duration = Duration::from_secs(2);
/// How long a daemon that was seen, or one that is busy, older than this
/// client or stuck, may take to answer.
const ANSWER_WAIT: Duration = Duration::from_secs(20);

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

    /// Whether sending the same message again may succeed later. A resend
    /// is always safe: the daemon keeps one copy and repeats its receipt.
    fn retryable(&self) -> bool {
        matches!(
            self.code,
            "daemon_unreachable" | "daemon_outdated" | "mailbox_full" | "internal"
        )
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
            println!("{}", refusal(&failure));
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
        "state": receipt.state,
        "text": receipt.text,
    })
}

fn refusal(failure: &Failure) -> serde_json::Value {
    json!({"ok": false, "error": {
        "code": failure.code,
        "retryable": failure.retryable(),
        "message": failure.message,
    }})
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
        scheduled_wake: arguments.scheduled_wake,
        body,
    })
}

/// A UUID argument in its hyphenated form, in either case, wrapped in an ID
/// type so this crate need not name the UUID crate.
fn uuid_argument(flag: &str, value: Option<&str>) -> Result<MailId, String> {
    let value = value.ok_or_else(|| format!("{flag} UUID is required"))?;
    match value.parse::<MailId>() {
        Ok(id) if id.0.hyphenated().to_string() == value.to_ascii_lowercase() => Ok(id),
        _ => Err(format!(
            "{flag} must be a hyphenated UUID such as 0193f1c2-7a4b-7c3d-9e8f-0a1b2c3d4e5f"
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
/// resend is safe, so a connection that drops after sending, or a request
/// that gets no answer in time, is retried or reported as unreachable.
async fn deliver(
    paths: &RuntimePaths,
    request: ExternalMailRequest,
) -> Result<ExternalMailReceipt, Failure> {
    let mut wait = Wait::default();
    loop {
        let error = match attempt(paths, &request, ANSWER_WAIT).await {
            Ok(result) => return answer(result),
            Err(error) => error,
        };
        let trouble = trouble(&error);
        match wait.next(trouble, paths) {
            Some(delay) => tokio::time::sleep(delay).await,
            None => return Err(failure(paths, error, trouble, wait.transition)),
        }
    }
}

/// One connection and one request. Connecting takes at most two seconds,
/// and the answer at most `limit`: a daemon that accepts the connection but
/// never answers fails as `TimedOut`.
async fn attempt(
    paths: &RuntimePaths,
    request: &ExternalMailRequest,
    limit: Duration,
) -> quip_runtime::Result<ServerResult> {
    let mut client: Client = daemon_state::connect_once(paths).await?;
    let action = ClientAction::DeliverExternalMail(Box::new(request.clone()));
    match tokio::time::timeout(limit, client.request(action)).await {
        Ok(result) => result,
        Err(_) => Err(RuntimeError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "the Quip daemon at {} accepted the connection but did not answer within {} seconds",
                paths.socket().display(),
                limit.as_secs()
            ),
        ))),
    }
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

/// What a failed attempt says about the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trouble {
    /// No daemon listens. `stale` when a socket is there but refuses, as
    /// one a killed daemon left behind does.
    Absent { stale: bool },
    /// The daemon dropped the connection, or refuses new work while it
    /// drains to stop, as for an update or a restart.
    Leaving,
    /// The daemon is busy.
    Busy,
    /// Connecting took too long (`answered: false`), or the daemon accepted
    /// the request and did not answer within [`ANSWER_WAIT`].
    Stuck { answered: bool },
    /// The daemon is older than this client.
    Outdated,
    /// Anything else, which waiting does not fix.
    Other,
}

fn trouble(error: &RuntimeError) -> Trouble {
    match error {
        RuntimeError::Io(io) => match io.kind() {
            std::io::ErrorKind::NotFound => Trouble::Absent { stale: false },
            std::io::ErrorKind::ConnectionRefused => Trouble::Absent { stale: true },
            std::io::ErrorKind::TimedOut => Trouble::Stuck {
                answered: io.to_string().contains("did not answer"),
            },
            std::io::ErrorKind::PermissionDenied => Trouble::Other,
            _ => Trouble::Leaving,
        },
        RuntimeError::WorkerStopped => Trouble::Leaving,
        error if daemon_state::is_draining(error) => Trouble::Leaving,
        RuntimeError::Remote(remote) if remote.code == ErrorCode::Busy => Trouble::Busy,
        RuntimeError::Remote(remote) if outdated(remote) => Trouble::Outdated,
        _ => Trouble::Other,
    }
}

/// The wait across attempts: when the first one failed, whether a daemon
/// or its socket was seen since, and the service's state last read.
#[derive(Default)]
struct Wait {
    since: Option<Instant>,
    seen: bool,
    backoff: Backoff,
    transition: Option<DaemonTransition>,
    verification: daemon_state::VerificationWait,
}

impl Wait {
    /// The delay before the next attempt after `trouble`, or `None` once
    /// the wait for it is over. The waits run from the first failure, not
    /// from the start of the command.
    fn next(&mut self, trouble: Trouble, paths: &RuntimePaths) -> Option<Duration> {
        let since = *self.since.get_or_insert_with(Instant::now);
        let waited = since.elapsed();
        self.next_after(trouble, waited, |verification| {
            let state = daemon_state::daemon_transition(paths);
            if matches!(trouble, Trouble::Absent { .. }) {
                verification.observe(paths, &state, waited);
            }
            state
        })
    }

    fn next_after(
        &mut self,
        trouble: Trouble,
        waited: Duration,
        transition: impl FnOnce(&mut daemon_state::VerificationWait) -> DaemonTransition,
    ) -> Option<Duration> {
        if !matches!(trouble, Trouble::Absent { stale: false } | Trouble::Other) {
            self.seen = true;
        }
        let service = |wait: &mut Self, floor: Duration| {
            let state = transition(&mut wait.verification);
            let patience = if state == DaemonTransition::AwaitingActivation {
                Duration::ZERO
            } else if matches!(trouble, Trouble::Absent { .. }) {
                wait.verification.patience(&state).max(floor)
            } else {
                state.patience().max(floor)
            };
            wait.transition = Some(state);
            patience
        };
        let allowed = match trouble {
            Trouble::Absent { .. } => {
                let floor = if self.seen { ANSWER_WAIT } else { SOCKET_WAIT };
                service(self, floor)
            }
            Trouble::Leaving | Trouble::Outdated => service(self, ANSWER_WAIT),
            Trouble::Busy | Trouble::Stuck { answered: false } => ANSWER_WAIT,
            // The attempt itself waited the whole answer wait.
            Trouble::Stuck { answered: true } | Trouble::Other => Duration::ZERO,
        };
        (waited < allowed).then(|| self.backoff.next_delay())
    }
}

/// Whether the daemon is older than this client: it speaks another protocol
/// or cannot read the action.
fn outdated(error: &quip_types::ProtocolError) -> bool {
    error.code == ErrorCode::VersionMismatch
        || (error.code == ErrorCode::InvalidRequest
            && error.message.contains("cannot read this request"))
}

/// The failure an attempt's error ends the wait with. Only the refusals in
/// a receipt carry the contract codes for a chat or a message; any other
/// error the daemon returns is `internal`, which a host may retry.
fn failure(
    paths: &RuntimePaths,
    error: RuntimeError,
    trouble: Trouble,
    transition: Option<DaemonTransition>,
) -> Failure {
    let advice = transition
        .as_ref()
        .filter(|state| **state != DaemonTransition::NoService)
        .map(|state| format!("; {}", state.advice()))
        .unwrap_or_default();
    match (&error, trouble) {
        (RuntimeError::Remote(remote), Trouble::Outdated) => Failure::new(
            "daemon_outdated",
            format!(
                "the daemon is older than this client and cannot accept external mail; \
                 run `quip restart` ({})",
                remote.message
            ),
        ),
        (RuntimeError::Io(_), Trouble::Absent { .. }) => {
            let message = crate::exit::connect_error(paths, error).to_string();
            Failure::new("daemon_unreachable", message)
        }
        (_, Trouble::Leaving | Trouble::Busy | Trouble::Stuck { .. }) => {
            Failure::new("daemon_unreachable", format!("{error}{advice}"))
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
            ("invalid_arguments", 2, false),
            ("invalid_body", 2, false),
            ("conflict", 3, false),
            ("archived", 3, false),
            ("cancelled", 3, false),
            ("not_deliverable", 3, false),
            ("mailbox_full", 3, true),
            ("daemon_outdated", 3, true),
            ("refused", 3, false),
            ("session_not_found", 7, false),
            ("daemon_unreachable", 8, true),
            ("internal", 1, true),
        ];
        for (code, status, retryable) in cases {
            let failure = Failure::new(code, "");
            assert_eq!(failure.exit.code(), status, "{code}");
            assert_eq!(failure.retryable(), retryable, "{code}");
            assert_eq!(
                refusal(&failure),
                json!({"ok": false, "error": {"code": code, "retryable": retryable, "message": ""}})
            );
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
            assert!(cases.iter().any(|(known, _, _)| *known == code), "{code}");
        }
    }

    #[test]
    fn uuids_are_hyphenated_in_either_case() {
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

    fn remote(code: ErrorCode, message: &str) -> RuntimeError {
        RuntimeError::Remote(quip_types::ProtocolError::new(code, message))
    }

    fn io(kind: std::io::ErrorKind, message: &str) -> RuntimeError {
        RuntimeError::Io(std::io::Error::new(kind, message))
    }

    #[test]
    fn errors_are_sorted_by_what_waiting_can_fix() {
        let unread = remote(
            ErrorCode::InvalidRequest,
            "the daemon cannot read this request (unknown variant); if Quip was updated, run \
             `quip restart` so the daemon matches this client",
        );
        assert_eq!(trouble(&unread), Trouble::Outdated);
        assert_eq!(
            trouble(&remote(ErrorCode::VersionMismatch, "v")),
            Trouble::Outdated
        );
        assert_eq!(
            trouble(&remote(ErrorCode::InvalidRequest, "other")),
            Trouble::Other
        );
        assert_eq!(trouble(&remote(ErrorCode::Busy, "busy")), Trouble::Busy);
        assert_eq!(
            trouble(&remote(
                ErrorCode::Busy,
                quip_types::SHUTDOWN_ADMISSION_CLOSED
            )),
            Trouble::Leaving
        );
        for code in [
            ErrorCode::NotFound,
            ErrorCode::Conflict,
            ErrorCode::Internal,
        ] {
            assert_eq!(trouble(&remote(code, "x")), Trouble::Other, "{code:?}");
        }
        use std::io::ErrorKind;
        assert_eq!(
            trouble(&io(ErrorKind::NotFound, "x")),
            Trouble::Absent { stale: false }
        );
        assert_eq!(
            trouble(&io(ErrorKind::ConnectionRefused, "x")),
            Trouble::Absent { stale: true }
        );
        assert_eq!(
            trouble(&io(ErrorKind::UnexpectedEof, "x")),
            Trouble::Leaving
        );
        assert_eq!(
            trouble(&io(ErrorKind::TimedOut, "timed out connecting")),
            Trouble::Stuck { answered: false }
        );
        assert_eq!(
            trouble(&io(
                ErrorKind::TimedOut,
                "accepted the connection but did not answer"
            )),
            Trouble::Stuck { answered: true }
        );
        assert_eq!(
            trouble(&io(ErrorKind::PermissionDenied, "x")),
            Trouble::Other
        );
    }

    #[test]
    fn daemon_errors_other_than_refusals_are_internal() {
        let paths = RuntimePaths::new("/nonexistent/state", "/nonexistent/config").unwrap();
        for code in [
            ErrorCode::NotFound,
            ErrorCode::Conflict,
            ErrorCode::InvalidRequest,
            ErrorCode::Internal,
        ] {
            let error = remote(code, "store said no");
            let trouble = trouble(&error);
            let failure = failure(&paths, error, trouble, None);
            assert_eq!(failure.code, "internal", "{code:?}");
            assert_eq!(failure.exit.code(), 1);
            assert!(failure.retryable());
        }
    }

    /// The service's state, read once per judged failure.
    fn state(
        transition: DaemonTransition,
    ) -> impl FnOnce(&mut daemon_state::VerificationWait) -> DaemonTransition {
        move |_| transition
    }

    #[test]
    fn a_missing_socket_waits_from_the_first_failure_and_longer_once_a_daemon_was_seen() {
        let none = || state(DaemonTransition::NoService);
        let second = Duration::from_secs(1);
        // Never seen and no service: two seconds from the first failure,
        // however long the command ran before it.
        let mut wait = Wait::default();
        let absent = Trouble::Absent { stale: false };
        assert!(wait.next_after(absent, Duration::ZERO, none()).is_some());
        assert!(wait.next_after(absent, second, none()).is_some());
        assert!(wait.next_after(absent, 2 * second, none()).is_none());
        // A stale socket, a dropped connection or a draining daemon was a
        // daemon: its socket may be missing for the whole answer wait.
        for seen in [
            Trouble::Absent { stale: true },
            Trouble::Leaving,
            Trouble::Busy,
        ] {
            let mut wait = Wait::default();
            assert!(wait.next_after(seen, Duration::ZERO, none()).is_some());
            assert!(wait.next_after(absent, 19 * second, none()).is_some());
            assert!(wait.next_after(absent, 20 * second, none()).is_none());
        }
    }

    #[test]
    fn a_delivery_can_be_retried_after_operator_activation() {
        for trouble in [Trouble::Absent { stale: false }, Trouble::Leaving] {
            let mut wait = Wait::default();
            let pending = DaemonTransition::AwaitingActivation;
            assert!(
                wait.next_after(trouble, Duration::ZERO, state(pending.clone()))
                    .is_none()
            );
            assert_eq!(wait.transition, Some(pending));
        }
    }

    #[test]
    fn a_service_that_updates_restarts_or_starts_the_daemon_is_waited_for() {
        let second = Duration::from_secs(1);
        for (transition, patience) in [
            (DaemonTransition::Updating { revision: None }, 150),
            (DaemonTransition::Restarting, 150),
            (DaemonTransition::Starting, 90),
            (DaemonTransition::Stopped, 5),
        ] {
            for trouble in [Trouble::Absent { stale: false }, Trouble::Leaving] {
                let mut wait = Wait::default();
                let floor = if trouble == Trouble::Leaving { 20 } else { 2 };
                let last = patience.max(floor) - 1;
                assert!(
                    wait.next_after(trouble, last * second, state(transition.clone()))
                        .is_some(),
                    "{transition:?} {trouble:?}"
                );
                assert!(
                    wait.next_after(trouble, (last + 1) * second, state(transition.clone()))
                        .is_none(),
                    "{transition:?} {trouble:?}"
                );
                assert_eq!(wait.transition, Some(transition.clone()));
            }
        }
    }

    #[test]
    fn only_a_missing_socket_on_a_mac_gets_time_for_model_verification() {
        use std::{fs::File, os::unix::fs::OpenOptionsExt};
        let root = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(root.path(), root.path()).unwrap();
        let lock = File::options()
            .create_new(true)
            .mode(0o600)
            .write(true)
            .open(paths.config.join("model-startup-verification.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let elapsed = Duration::from_secs(100);
        let absent = Trouble::Absent { stale: false };
        let mut wait = Wait::default();
        let retry = wait.next_after(absent, elapsed, |verification| {
            verification.observe(&paths, &DaemonTransition::Starting, elapsed);
            DaemonTransition::Starting
        });
        assert_eq!(retry.is_some(), cfg!(target_os = "macos"));
        assert!(
            wait.next_after(
                Trouble::Outdated,
                elapsed,
                state(DaemonTransition::Starting)
            )
            .is_none()
        );
    }

    #[test]
    fn a_daemon_that_never_answers_ends_the_wait() {
        let mut wait = Wait::default();
        let service = || state(DaemonTransition::Restarting);
        // The attempt itself waited the answer wait.
        assert!(
            wait.next_after(Trouble::Stuck { answered: true }, Duration::ZERO, service())
                .is_none()
        );
        // A connection that takes too long is tried again within it.
        let mut wait = Wait::default();
        let stuck = Trouble::Stuck { answered: false };
        assert!(wait.next_after(stuck, Duration::ZERO, service()).is_some());
        assert!(
            wait.next_after(stuck, Duration::from_secs(20), service())
                .is_none()
        );
        assert!(
            Wait::default()
                .next_after(Trouble::Other, Duration::ZERO, service())
                .is_none()
        );
    }
}
