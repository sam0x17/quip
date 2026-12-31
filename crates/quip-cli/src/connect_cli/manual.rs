//! One explicit update over the existing SSH master. The host chooses
//! its own launcher and source. A lost reply never triggers a retry.
use super::Options;
use crate::update_cli::manual::{self, Outcome, Remote};
use quip_runtime::{
    RuntimePaths,
    binding::{self, BindingCheck},
};
use quip_types::CommandId;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::timeout;

const RECORD: &str = "QUIP_MANUAL_UPDATE_1 ";
const WAIT: Duration = Duration::from_secs(60 * 60);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Packet {
    manual_update_v1: CommandId,
    socket: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    id: CommandId,
    outcome: Outcome,
}

impl Packet {
    fn matches(&self, paths: &RuntimePaths) -> bool {
        !paths.is_remote()
            && self.socket == paths.socket()
            && binding::check(paths) == BindingCheck::Bound
    }
}

pub(super) async fn serve(paths: &RuntimePaths, packet: Packet) -> super::Result<()> {
    if !packet.matches(paths) {
        return Err("The remote Quip installation changed.".into());
    }
    let reply = Reply {
        id: packet.manual_update_v1,
        outcome: manual::run(paths).await,
    };
    println!("{RECORD}{}", serde_json::to_string(&reply)?);
    Ok(())
}

pub(super) fn remote(options: &Options, control: &Path, socket: &Path) -> Remote {
    let mut options = options.clone();
    options.resume(None);
    let bound = options.bound_socket.take().filter(|path| path == socket);
    let control = control.to_owned();
    Arc::new(move || {
        let options = options.clone();
        let control = control.clone();
        Box::pin(request(bound.clone(), async move |packet: Packet| {
            options.exchange(&control, &packet).await
        }))
    })
}

async fn request(
    socket: Option<PathBuf>,
    exchange: impl AsyncFnOnce(Packet) -> super::Result<Vec<u8>>,
) -> Outcome {
    let Some(socket) = socket else {
        return Outcome::Unconfirmed;
    };
    let id = CommandId::new();
    let packet = Packet {
        manual_update_v1: id,
        socket,
    };
    let Ok(Ok(out)) = timeout(WAIT, exchange(packet)).await else {
        return Outcome::Unconfirmed;
    };
    parse(&out, id).unwrap_or(Outcome::Unconfirmed)
}

fn parse(out: &[u8], id: CommandId) -> Option<Outcome> {
    let line = std::str::from_utf8(out).ok()?.lines().next_back()?;
    let reply: Reply = serde_json::from_str(line.strip_prefix(RECORD)?).ok()?;
    (reply.id == id).then_some(reply.outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect_cli::{Selection, automatic, compatibility};

    #[test]
    fn explicit_update_requires_the_attached_socket_and_its_bound_config() {
        let (root, paths) = crate::fake_daemon::paths();
        drop(quip_runtime::StateGuard::acquire(&paths).unwrap());
        let mut paths = RuntimePaths::new(paths.state, paths.config).unwrap();
        let other = RuntimePaths::new(paths.state.clone(), root.path().join("other")).unwrap();
        let packet = Packet {
            manual_update_v1: CommandId::new(),
            socket: paths.socket(),
        };
        assert!(packet.matches(&paths));
        assert_eq!(other.socket(), paths.socket());
        assert!(!packet.matches(&other));
        paths.remote = true;
        assert!(!packet.matches(&paths));
        paths.remote = false;
        let bytes = serde_json::to_vec(&packet).unwrap();
        assert!(serde_json::from_slice::<Selection>(&bytes).is_err());
        assert!(serde_json::from_slice::<compatibility::Open>(&bytes).is_err());
        assert!(serde_json::from_slice::<compatibility::Probe>(&bytes).is_err());
        assert!(serde_json::from_slice::<automatic::Packet>(&bytes).is_err());
        let mut mixed = serde_json::to_value(&packet).unwrap();
        mixed["new"] = true.into();
        assert!(serde_json::from_value::<Packet>(mixed).is_err());
        let changed = Packet {
            socket: paths.state.join("different.sock"),
            ..packet
        };
        assert!(!changed.matches(&paths));
    }

    #[tokio::test]
    async fn only_the_final_matching_update_receipt_counts() {
        let socket = PathBuf::from("/remote/daemon.sock");
        let outcome = request(Some(socket.clone()), async |packet: Packet| {
            assert_eq!(packet.socket, socket);
            let id = packet.manual_update_v1;
            let reply = Reply {
                id,
                outcome: Outcome::Updated,
            };
            let line = format!(
                "banner\n{RECORD}{}\n",
                serde_json::to_string(&reply).unwrap()
            );
            assert_eq!(parse(line.as_bytes(), CommandId::new()), None);
            assert_eq!(parse(format!("{line}extra").as_bytes(), id), None);
            assert_eq!(parse(line.replace("updated", "/path").as_bytes(), id), None);
            assert_eq!(parse(b"QUIP_UPDATE_CHECK_1 3000", id), None);
            Ok(line.into_bytes())
        })
        .await;
        assert_eq!(outcome, Outcome::Updated);
    }

    #[tokio::test(start_paused = true)]
    async fn no_update_on_an_unbound_peer_and_no_replay_after_loss() {
        let socket = Some(PathBuf::from("/remote/daemon.sock"));
        let unbound = request(None, async |_| panic!("unbound connection")).await;
        assert_eq!(unbound, Outcome::Unconfirmed);
        let failed = request(socket.clone(), async |_| Err("SSH failed".into())).await;
        assert_eq!(failed, Outcome::Unconfirmed);
        let start = tokio::time::Instant::now();
        let lost = request(socket, async |_| std::future::pending().await).await;
        assert_eq!(lost, Outcome::Unconfirmed);
        assert!((WAIT..WAIT + Duration::from_secs(1)).contains(&start.elapsed()));
    }
}
