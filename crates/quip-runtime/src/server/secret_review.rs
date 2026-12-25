//! Socket eligibility for private review. An authenticated
//! local socket alone cannot distinguish a terminal from a raw IPC bridge.

use super::*;

pub(super) const ENABLED: bool = cfg!(any(test, feature = "native-secrets"))
    && cfg!(any(target_os = "linux", target_os = "macos"));

#[cfg(any(test, feature = "native-secrets"))]
pub(super) mod installed;

/// Pin kernel evidence once at accept. Neither a rebind nor a lifecycle
/// reply can introduce a different peer to this socket.
pub(super) struct Peer {
    process: Option<ProcessIdentity>,
}

impl Peer {
    pub(super) fn capture(
        socket: &UnixStream,
        pid: Option<i32>,
        tool: bool,
        #[cfg(test)] fixture: Option<u32>,
    ) -> Self {
        let process = pid
            .filter(|&raw| {
                raw > 0
                    && eligible(
                        socket,
                        pid,
                        tool,
                        #[cfg(test)]
                        fixture,
                    )
            })
            .and_then(|raw| Self::inspect(raw as u32));
        Self { process }
    }

    fn inspect(pid: u32) -> Option<ProcessIdentity> {
        use quip_tools::process::{ProcessInspector, SystemInspector};
        SystemInspector::default().identity(pid).ok()?
    }

    pub(super) fn current(&self, socket: &UnixStream) -> Option<&ProcessIdentity> {
        let process = self.process.as_ref()?;
        let pid = i32::try_from(process.pid).ok()?;
        if !eligible(
            socket,
            Some(pid),
            false,
            #[cfg(test)]
            Some(process.pid),
        ) || Self::inspect(process.pid).as_ref() != Some(process)
        {
            return None;
        }
        Some(process)
    }
}

fn eligible(
    stream: &UnixStream,
    pid: Option<i32>,
    tool_connection: bool,
    #[cfg(test)] review_peer: Option<u32>,
) -> bool {
    #[cfg(test)]
    let permitted = pid == Some(review_peer.unwrap_or_else(std::process::id) as i32);
    #[cfg(not(test))]
    let permitted = pid.is_some_and(|raw| raw > 0 && raw as u32 != std::process::id());
    ENABLED
        && permitted
        && !tool_connection
        && stream.peer_cred().is_ok_and(|peer| {
            peer.pid() == pid && peer.uid() == rustix::process::geteuid().as_raw()
        })
        && !quip_tools::is_tool_process(pid)
}

/// A single exact-length transfer after a correlated acknowledgment.
/// Do not put the body into the framed reader's reusable buffer.
pub(super) async fn receive(
    secrets: &crate::execution::SecretConnection,
    socket: &mut UnixStream,
    peer: &Peer,
    admission: &Admission,
    #[cfg(any(test, feature = "native-secrets"))] check: &installed::Check<'_>,
    reply: &secret_use::Reply,
) -> bool {
    use quip_secrets::active::{MAX_BYTES, ProtectedBytes};
    use secret_use::Reply;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let length = match reply {
        #[cfg(test)]
        Reply::Receive { length, .. } => *length,
        Reply::ReceiveAnswer { ask, length } if ENABLED && ask.valid() => *length,
        _ => return false,
    } as usize;
    if !(1..=MAX_BYTES).contains(&length) {
        return false;
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        #[cfg(any(test, feature = "native-secrets"))]
        check.attached(socket)?;
        let mut value = ProtectedBytes::new(vec![0; length]);
        socket.read_exact(&mut value).await.ok()?;
        let _permit = admission.enter().ok()?;
        peer.current(socket)?;
        #[cfg(any(test, feature = "native-secrets"))]
        installed::allowed(socket, check.transfer(socket))
            .await
            .then_some(())?;
        match reply {
            #[cfg(test)]
            Reply::Receive {
                attachment,
                reference,
                ..
            } => {
                secrets
                    .protect(*attachment, reference.clone(), value)
                    .await?
            }
            Reply::ReceiveAnswer { ask, .. } => secrets.stage_answer(*ask, value).await?,
            _ => return None,
        }
        #[cfg(any(test, feature = "native-secrets"))]
        installed::allowed(socket, check.confirm(socket))
            .await
            .then_some(())?;
        peer.current(socket)?;
        socket.write_all(&[1]).await.ok()
    })
    .await
    .is_ok_and(|result| result.is_some())
}

/// Process private bytes only after an exact, correlated response left the
/// socket. Never return to the framed reader after a partial submission.
pub(super) async fn receive_batch(
    secrets: &crate::execution::SecretConnection,
    socket: &mut UnixStream,
    peer: &Peer,
    admission: &Admission,
    #[cfg(any(test, feature = "native-secrets"))] check: &installed::Check<'_>,
    batch: &secret_use::NativeBatch,
) -> bool {
    use quip_secrets::active::ProtectedBytes;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if !ENABLED || !batch.valid() {
        return false;
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut values = Vec::with_capacity(batch.entries.len());
        for entry in &batch.entries {
            #[cfg(any(test, feature = "native-secrets"))]
            check.attached(socket)?;
            let mut value = ProtectedBytes::new(vec![0; entry.length as usize]);
            socket.read_exact(&mut value).await.ok()?;
            #[cfg(any(test, feature = "native-secrets"))]
            check.attached(socket)?;
            values.push(value);
        }
        let _permit = admission.enter().ok()?;
        peer.current(socket)?;
        #[cfg(any(test, feature = "native-secrets"))]
        installed::allowed(socket, check.transfer(socket))
            .await
            .then_some(())?;
        secrets.stage_values(batch, values).await?;
        #[cfg(any(test, feature = "native-secrets"))]
        installed::allowed(socket, check.confirm(socket))
            .await
            .then_some(())?;
        peer.current(socket)?;
        socket.write_all(&[1]).await.ok()
    })
    .await
    .is_ok_and(|outcome| outcome.is_some())
}

/// Forget the previous binding before the attempted transition, even if
/// it names the same session or the transition eventually fails.
pub(super) fn rebinds(action: &ClientAction) -> bool {
    match action {
        ClientAction::BindSession { .. }
        | ClientAction::BindEphemeral { .. }
        | ClientAction::OpenAnonymous { .. }
        | ClientAction::OpenEphemeral { .. } => true,
        ClientAction::Execute(command) => matches!(
            command.command,
            Command::SelectBranch { .. }
                | Command::NavigateTree { .. }
                | Command::ArchiveSession { .. }
        ),
        _ => false,
    }
}

pub(super) use crate::execution::ReviewRoot as Root;

pub(super) fn denied() -> ProtocolError {
    protocol(ErrorCode::InvalidRequest, "Secret review unavailable.")
}

/// Avoid reflecting an unexpected field or enum value in a parse error.
/// Inspect only the action tag of an otherwise undecodable frame.
pub(super) fn malformed(frame: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Request {
        action: Action,
    }
    #[derive(serde::Deserialize)]
    struct Action {
        #[serde(rename = "type")]
        tag: String,
    }
    serde_json::from_slice::<Request>(frame).is_ok_and(|r| r.action.tag == "secret_review")
}

#[cfg(test)]
mod journey;
#[cfg(test)]
pub(crate) use journey::Audit;

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::secret_use::Exchange;

    #[tokio::test]
    async fn only_local_identifiable_non_tool_test_peers_are_eligible() {
        let (_client, socket) = UnixStream::pair().unwrap();
        let pid = socket.peer_cred().unwrap().pid();
        assert!(!eligible(&socket, pid, true, None));
        assert!(!eligible(&socket, None, false, None));
        assert!(!eligible(&socket, Some(-1), false, None));
        assert!(!eligible(&socket, pid, false, Some(std::process::id() + 1)));
        #[cfg(target_os = "linux")]
        {
            assert!(eligible(&socket, pid, false, None));
            let mut peer = Peer::capture(&socket, pid, false, None);
            assert!(peer.current(&socket).is_some());
            peer.process
                .as_mut()
                .unwrap()
                .boot_identity
                .push_str("-stale");
            assert!(peer.current(&socket).is_none());
            assert!(
                Peer::capture(&socket, pid, true, None)
                    .current(&socket)
                    .is_none()
            );
        }
    }

    #[test]
    fn only_the_bound_live_root_and_branch_can_attach() {
        let id = SessionId::new();
        let branch = BranchId::new();
        let mut session = Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/synthetic".into(),
            name: "test".into(),
            environment: None,
            active_branch: branch,
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        };
        let bound = Root::new(&session).unwrap();
        assert!(bound.accepts(&Exchange::Attach {
            registration: CommandId::new(),
            root: id,
            branch
        }));
        assert!(!bound.accepts(&Exchange::Attach {
            registration: CommandId::new(),
            root: SessionId::new(),
            branch
        }));
        assert!(!bound.accepts(&Exchange::Attach {
            registration: CommandId::new(),
            root: id,
            branch: BranchId::new()
        }));
        assert!(rebinds(&ClientAction::BindSession { session_id: id }));
        session.metadata_revision += 2;
        assert_ne!(Root::new(&session), Some(bound));
        session.archived = true;
        assert!(Root::new(&session).is_none());
        session.archived = false;
        session.parent_id = Some(SessionId::new());
        assert!(Root::new(&session).is_none());
        session.parent_id = None;
        session.root_id = SessionId::new();
        assert!(Root::new(&session).is_none());
    }

    #[test]
    fn malformed_exchange_never_echoes_supplied_text() {
        let request = ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: CommandId::new(),
            action: ClientAction::SecretReview(Box::new(Exchange::Poll {
                attachment: CommandId::new(),
                references: Vec::new(),
            })),
        };
        let mut frame = serde_json::to_value(request).unwrap();
        frame["action"]["data"]["kind"] = "synthetic-invalid".into();
        let bytes = serde_json::to_vec(&frame).unwrap();
        let parse = serde_json::from_slice::<ClientRequest>(&bytes).unwrap_err();
        let response = undecodable(&bytes, &parse).unwrap();
        assert_eq!(response.result.unwrap_err().message, denied().message);
    }
}
