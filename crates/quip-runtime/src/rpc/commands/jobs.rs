//! The jobs the daemon runs for a command: `bash` and `abort_bash`.
//!
//! `bash` starts in the order of the changes, then gives up its place and
//! follows the shell on general connections every 100 ms until it ends.
//! Once started, `cancel` asks the daemon to stop the shell, and the
//! command succeeds with `cancelled: true` when the shell has ended. A
//! command dropped without `cancel`, as when the host leaves, leaves the
//! shell running.
//!
//! `bash` writes the shell's output as `bash_execution_update {id, delta}`
//! records, taken exactly from the running output's byte offsets. Output
//! that fell between two polls is skipped, and the next record says
//! `"gap": true`. When the command ends, the records finish its output:
//! from the final output, or from the full captured output when the final
//! one is shortened, or with a last `gap` record when neither can continue
//! them exactly.

use super::{Answer, Data, Outcome, Request, fields};
use crate::rpc::{
    Shared,
    events::{Delta, delta},
    output::Mark,
    pool::Pool,
    requests::Slot,
    unexpected,
};
use quip_types::{
    BlobRef, ClientAction, CommandId, MAX_BLOB_CHUNK_BYTES, ServerResult, UserShellAction,
    UserShellRecord, UserShellRequest, UserShellScope, UserShellStatus,
    rpc::{RpcBlobRef, RpcError, RpcErrorCode},
};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{sync::Arc, time::Duration};

const SHELL_POLL: Duration = Duration::from_millis(100);
/// The first wait before a request the daemon did not answer is sent again,
/// doubled after each failure.
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_secs(2);
/// Sends of a job's start, which holds up the changes read after it.
const START_ATTEMPTS: usize = 5;

/// Whether a request may pass when sent again: the connection broke or the
/// daemon did not answer in time.
fn transient(error: &RpcError) -> bool {
    matches!(
        error.code,
        RpcErrorCode::DaemonUnavailable | RpcErrorCode::DaemonTimeout
    )
}

/// Sends `action` on a general connection, again with backoff while the
/// daemon cannot be reached, at most `attempts` times when given. Every
/// action sent this way carries its job's ID, so a send that reached the
/// daemon before the connection broke is answered the same way again.
async fn persist(
    pool: &Arc<Pool>,
    action: &ClientAction,
    attempts: Option<usize>,
) -> Result<ServerResult, RpcError> {
    let mut wait = FIRST_RETRY;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let answer = async {
            let mut lease = pool.general().await?;
            lease.request(action.clone()).await
        }
        .await;
        match answer {
            Err(error) if transient(&error) && attempts.is_none_or(|limit| attempt < limit) => {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(LAST_RETRY);
            }
            answer => return answer,
        }
    }
}

/// Where the event stream must reach before a job's answer: the chat's
/// journal head after the job ended. A job whose head cannot be read is
/// answered without waiting, since its result is known.
async fn head(pool: &Arc<Pool>) -> Option<Mark> {
    let wait = ClientAction::WaitEvents {
        session_id: pool.binding.session_id,
        after: 0,
        limit: 0,
        preview: None,
        wait_ms: 0,
    };
    match persist(pool, &wait, Some(START_ATTEMPTS)).await {
        Ok(ServerResult::EventWait(wait)) => {
            Some(Mark::new(pool.binding.generation, wait.session_head))
        }
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bash {
    command: String,
    #[serde(default)]
    exclude_from_context: bool,
}

/// `bash`: runs a shell command in the chat's directory, as `!` does,
/// writing its output as it arrives, and answers when it ends.
pub(super) async fn bash(
    shared: &Arc<Shared>,
    request: Request<'_>,
    slot: &mut Slot,
    record: Value,
) -> Result<Answer, RpcError> {
    let Bash {
        command,
        exclude_from_context,
    } = fields("bash", record)?;
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let ServerResult::Session(session) = pool
        .general()
        .await?
        .request(ClientAction::GetSession { session_id })
        .await?
    else {
        return Err(unexpected("chat"));
    };
    let shell = UserShellRequest {
        id: CommandId::new(),
        session_id,
        branch_id: session.active_branch,
        command,
        exclude_from_context,
    };
    let (scope, id) = (shell.scope(), shell.id);
    let start = ClientAction::UserShell(Box::new(UserShellAction::Start(shell)));
    request.ticket.submit()?;
    let mut shell = shell_record(persist(&pool, &start, Some(START_ATTEMPTS)).await?)?;
    slot.leave();
    let updates = Updates {
        shared,
        id: request.id,
    };
    let mut streamed = Streamed::new();
    let mut cancelling = false;
    while shell.status == UserShellStatus::Running {
        if let Some(update) = streamed.running(&shell) {
            updates.write(&update).await;
        }
        let next = tokio::select! {
            () = tokio::time::sleep(SHELL_POLL) => UserShellAction::Inspect { scope, id },
            () = request.ticket.cancelled(), if !cancelling => {
                cancelling = true;
                UserShellAction::Cancel { scope, id }
            }
        };
        let next = ClientAction::UserShell(Box::new(next));
        shell = shell_record(persist(&pool, &next, None).await?)?;
    }
    match streamed.finished(&shell) {
        Rest::Text(update) => {
            if let Some(update) = update {
                updates.write(&update).await;
            }
        }
        Rest::Captured { artifact, from } => {
            if read_captured(&pool, &updates, &artifact, from)
                .await
                .is_err()
            {
                updates.write(&Update::lost()).await;
            }
        }
        Rest::Lost => updates.write(&Update::lost()).await,
    }
    shared.output.fence().await;
    Ok(Answer {
        data: Data::Value(bash_result(shell)),
        receipt: None,
        through: head(&pool).await,
    })
}

fn shell_record(result: ServerResult) -> Result<UserShellRecord, RpcError> {
    match result {
        ServerResult::UserShell(Some(record)) => Ok(*record),
        ServerResult::UserShell(None) => Err(RpcError::new(
            RpcErrorCode::Internal,
            "The quip daemon has no record of the shell command; check what it did",
        )),
        _ => Err(unexpected("shell")),
    }
}

/// The `bash` answer: the final output, how the command ended, and the full
/// output when the final one is shortened or was not valid UTF-8.
fn bash_result(shell: UserShellRecord) -> Value {
    let mut result = Map::new();
    result.insert("output".into(), shell.output.into());
    let cancelled = shell.status == UserShellStatus::Cancelled;
    match shell.status {
        UserShellStatus::Completed { exit_code } => {
            result.insert("exitCode".into(), exit_code.into());
        }
        UserShellStatus::Failed(failure) => {
            result.insert("failure".into(), failure.into());
        }
        UserShellStatus::Interrupted => {
            result.insert(
                "failure".into(),
                "The shell command was interrupted before it finished.".into(),
            );
        }
        UserShellStatus::Running | UserShellStatus::Cancelled => {}
    }
    result.insert("cancelled".into(), cancelled.into());
    result.insert("truncated".into(), shell.truncated.into());
    if let Some(artifact) = shell.artifact {
        result.insert(
            "fullOutput".into(),
            serde_json::to_value(RpcBlobRef::from(artifact)).expect("references serialize"),
        );
    }
    result.into()
}

/// One `bash_execution_update` record.
#[derive(Debug, PartialEq, Eq)]
struct Update {
    delta: String,
    /// Output was skipped before `delta`.
    gap: bool,
}

impl Update {
    /// The record that ends output the records cannot finish exactly.
    fn lost() -> Self {
        Self {
            delta: String::new(),
            gap: true,
        }
    }
}

/// Where a `bash` command writes its records.
struct Updates<'a> {
    shared: &'a Arc<Shared>,
    /// The command's `id`, which each record repeats.
    id: Option<&'a str>,
}

impl Updates<'_> {
    async fn write(&self, update: &Update) {
        let mut record = Map::new();
        record.insert("type".into(), "bash_execution_update".into());
        if let Some(id) = self.id {
            record.insert("id".into(), id.into());
        }
        record.insert("delta".into(), update.delta.as_str().into());
        if update.gap {
            record.insert("gap".into(), true.into());
        }
        let line = serde_json::to_vec(&record).expect("records serialize");
        self.shared.output.event(line).await;
    }
}

/// What the records have shown of a shell's output.
#[derive(Debug)]
struct Streamed {
    /// The byte of the decoded output the records reached.
    end: u64,
    /// The records skipped nothing and replaced nothing, so `end` is also
    /// the byte of the raw output they reached.
    exact: bool,
}

/// What finishes the records once the command ended.
#[derive(Debug, PartialEq, Eq)]
enum Rest {
    /// The rest of the final output, if any.
    Text(Option<Update>),
    /// The full captured output from byte `from`.
    Captured { artifact: BlobRef, from: u64 },
    /// The records cannot be finished exactly.
    Lost,
}

impl Streamed {
    fn new() -> Self {
        Self {
            end: 0,
            exact: true,
        }
    }

    /// The record a running command's output adds, if any. The output is
    /// the newest part of the decoded output, from `output_offset`.
    fn running(&mut self, shell: &UserShellRecord) -> Option<Update> {
        let Delta { text, lost } = delta(&mut self.end, shell.output_offset, &shell.output);
        // A replaced invalid byte decodes to more bytes than it was.
        if lost > 0 || text.contains(char::REPLACEMENT_CHARACTER) {
            self.exact = false;
        }
        (lost > 0 || !text.is_empty()).then(|| Update {
            delta: text.to_owned(),
            gap: lost > 0,
        })
    }

    /// What finishes the records of a command that ended. A final output
    /// that is not shortened is the whole decoded output; a shortened one
    /// is not, but the full captured output is kept beside it.
    fn finished(&mut self, shell: &UserShellRecord) -> Rest {
        if !shell.truncated {
            let Delta { text, .. } = delta(&mut self.end, 0, &shell.output);
            return Rest::Text((!text.is_empty()).then(|| Update {
                delta: text.to_owned(),
                gap: false,
            }));
        }
        match &shell.artifact {
            Some(artifact) if self.exact && artifact.byte_length == self.end => Rest::Text(None),
            Some(artifact) if self.exact && artifact.byte_length > self.end => Rest::Captured {
                artifact: artifact.clone(),
                from: self.end,
            },
            _ => Rest::Lost,
        }
    }
}

/// Writes the full captured output from byte `from` as records, one per
/// chunk read, decoded as the running output is.
async fn read_captured(
    pool: &Arc<Pool>,
    updates: &Updates<'_>,
    artifact: &BlobRef,
    from: u64,
) -> Result<(), RpcError> {
    let mut decoder = Decoder::default();
    let mut offset = from;
    while offset < artifact.byte_length {
        let read = ClientAction::ReadBlob {
            reference: artifact.clone(),
            offset,
            length: MAX_BLOB_CHUNK_BYTES,
        };
        let ServerResult::BlobChunk {
            reference,
            offset: at,
            bytes,
        } = persist(pool, &read, Some(START_ATTEMPTS)).await?
        else {
            return Err(unexpected("blob"));
        };
        if &reference != artifact
            || at != offset
            || bytes.is_empty()
            || bytes.len() as u64 > artifact.byte_length - offset
        {
            return Err(RpcError::new(
                RpcErrorCode::Internal,
                "the daemon returned an invalid blob chunk",
            ));
        }
        offset += bytes.len() as u64;
        let text = decoder.push(&bytes, offset == artifact.byte_length);
        if !text.is_empty() {
            let update = Update {
                delta: text,
                gap: false,
            };
            updates.write(&update).await;
        }
    }
    Ok(())
}

/// Decodes bytes that arrive in pieces as `String::from_utf8_lossy` decodes
/// them whole: each invalid sequence becomes U+FFFD, and a character split
/// between pieces waits for the rest.
#[derive(Default)]
struct Decoder {
    pending: Vec<u8>,
}

impl Decoder {
    fn push(&mut self, bytes: &[u8], last: bool) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        let mut rest = self.pending.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text.push_str(std::str::from_utf8(valid).expect("checked above"));
                    match error.error_len() {
                        Some(invalid) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[invalid..];
                        }
                        // The bytes so far begin a character.
                        None if !last => {
                            rest = after;
                            break;
                        }
                        None => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &[];
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        text
    }
}

/// `abort_bash`: cancels the shell command running in the chat, whichever
/// client started it. Succeeds when none runs.
pub(super) async fn abort_bash(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let cancel = async {
        let ServerResult::Session(session) = pool
            .control(ClientAction::GetSession { session_id })
            .await?
        else {
            return Err(unexpected("chat"));
        };
        let scope = UserShellScope {
            session_id,
            branch_id: session.active_branch,
        };
        let active = UserShellAction::Active(scope);
        let ServerResult::UserShell(shell) = pool
            .control(ClientAction::UserShell(Box::new(active)))
            .await?
        else {
            return Err(unexpected("shell"));
        };
        if let Some(shell) = shell.filter(|shell| shell.status == UserShellStatus::Running) {
            let id = shell.request.id;
            let cancel = UserShellAction::Cancel { scope, id };
            pool.control(ClientAction::UserShell(Box::new(cancel)))
                .await?;
        }
        Ok(Data::None)
    };
    tokio::time::timeout(shared.tuning.request, cancel)
        .await
        .map_err(|_| {
            RpcError::new(
                RpcErrorCode::DaemonTimeout,
                "the quip daemon did not answer in time",
            )
        })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::SessionId;
    use serde_json::json;

    fn running(output: &str, output_offset: u64) -> UserShellRecord {
        UserShellRecord {
            request: UserShellRequest {
                id: CommandId::new(),
                session_id: SessionId::new(),
                branch_id: quip_types::BranchId::new(),
                command: "seq 1 100000".into(),
                exclude_from_context: true,
            },
            status: UserShellStatus::Running,
            output: output.into(),
            truncated: output_offset > 0,
            artifact: None,
            output_offset,
        }
    }

    fn finished(output: &str, artifact: Option<u64>) -> UserShellRecord {
        UserShellRecord {
            status: UserShellStatus::Completed { exit_code: 0 },
            truncated: artifact.is_some(),
            artifact: artifact.map(|byte_length| BlobRef {
                sha256: "0".repeat(64),
                byte_length,
                media_type: "application/octet-stream".into(),
            }),
            ..running(output, 0)
        }
    }

    fn text(delta: &str) -> Option<Update> {
        Some(Update {
            delta: delta.into(),
            gap: false,
        })
    }

    #[test]
    fn running_output_is_written_once_from_its_offsets() {
        let mut streamed = Streamed::new();
        assert_eq!(streamed.running(&running("", 0)), None);
        assert_eq!(streamed.running(&running("one\n", 0)), text("one\n"));
        // The same tail again adds nothing.
        assert_eq!(streamed.running(&running("one\n", 0)), None);
        // A tail that dropped its start continues where the records ended.
        assert_eq!(streamed.running(&running("e\ntwo\n", 2)), text("two\n"));
        assert_eq!(streamed.finished(&finished("one\ntwo\nend\n", None)), {
            Rest::Text(text("end\n"))
        });
        assert!(streamed.exact);
    }

    #[test]
    fn output_lost_between_polls_is_marked_as_a_gap() {
        let mut streamed = Streamed::new();
        streamed.running(&running("0123", 0));
        assert_eq!(
            streamed.running(&running("89", 8)),
            Some(Update {
                delta: "89".into(),
                gap: true,
            }),
            "bytes 4 to 8 were never seen"
        );
        assert!(!streamed.exact);
        // A final output that is not shortened is the whole output, so the
        // records still finish exactly.
        assert_eq!(
            streamed.finished(&finished("0123456789ab", None)),
            Rest::Text(text("ab"))
        );
        // A shortened one after a gap cannot be continued.
        let mut gapped = Streamed::new();
        gapped.running(&running("01", 0));
        gapped.running(&running("89", 8));
        assert_eq!(gapped.finished(&finished("9ab", Some(12))), Rest::Lost);
    }

    #[test]
    fn a_shortened_final_output_is_finished_from_the_captured_output() {
        let mut streamed = Streamed::new();
        streamed.running(&running("abc", 0));
        let shell = finished("tail only", Some(10));
        assert_eq!(
            streamed.finished(&shell),
            Rest::Captured {
                artifact: shell.artifact.clone().unwrap(),
                from: 3,
            }
        );
        // Everything was already written.
        let mut complete = Streamed::new();
        complete.running(&running("0123456789", 0));
        assert_eq!(
            complete.finished(&finished("6789", Some(10))),
            Rest::Text(None)
        );
        // A replacement character means the decoded and raw offsets differ.
        let mut replaced = Streamed::new();
        replaced.running(&running("a\u{FFFD}b", 0));
        assert_eq!(replaced.finished(&finished("b", Some(9))), Rest::Lost);
        // No captured output to read.
        let mut missing = Streamed::new();
        missing.running(&running("abc", 0));
        let shell = UserShellRecord {
            artifact: None,
            ..finished("c", Some(9))
        };
        assert_eq!(missing.finished(&shell), Rest::Lost);
    }

    #[test]
    fn captured_output_decodes_as_the_whole_would() {
        let bytes = "héllo wörld".as_bytes();
        for split in 0..=bytes.len() {
            let mut decoder = Decoder::default();
            let mut text = decoder.push(&bytes[..split], false);
            text.push_str(&decoder.push(&bytes[split..], true));
            assert_eq!(text, "héllo wörld", "split at {split}");
        }
        let invalid = b"a\xffb\xe2\x82";
        let mut decoder = Decoder::default();
        let mut text = decoder.push(&invalid[..3], false);
        assert_eq!(text, "a\u{FFFD}b");
        text.push_str(&decoder.push(&invalid[3..], false));
        assert_eq!(text, "a\u{FFFD}b", "a split character waits");
        text.push_str(&decoder.push(&[], true));
        assert_eq!(text, String::from_utf8_lossy(invalid));
    }

    #[test]
    fn the_answer_says_how_the_command_ended() {
        let completed = bash_result(finished("ok\n", None));
        assert_eq!(
            completed,
            json!({"output": "ok\n", "exitCode": 0, "cancelled": false, "truncated": false})
        );
        let cancelled = bash_result(UserShellRecord {
            status: UserShellStatus::Cancelled,
            ..finished("partial", Some(4096))
        });
        assert_eq!(cancelled["cancelled"], true);
        assert!(cancelled.get("exitCode").is_none(), "{cancelled}");
        assert_eq!(cancelled["truncated"], true);
        assert_eq!(cancelled["fullOutput"]["bytes"], 4096);
        let failed = bash_result(UserShellRecord {
            status: UserShellStatus::Failed("Shell execution did not finish normally.".into()),
            ..finished("", None)
        });
        assert_eq!(
            failed["failure"],
            "Shell execution did not finish normally."
        );
        assert_eq!(failed["cancelled"], false);
    }
}
