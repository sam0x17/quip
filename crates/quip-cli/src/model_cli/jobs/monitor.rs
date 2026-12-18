//! Model install progress for the local status dashboard.
use super::{
    Client, ClientAction, Duration, ModelCommand, ModelJob, ModelJobList, ModelReply, RuntimePaths,
    STATUS_WAIT, ServerResult, check_location, status_jobs, status_lines,
};
use crate::model_cli::inventory::obsolete_failure;
use quip_tui::dashboard::ModelJobs;
use std::{path::Path, time::Instant};
use tokio::{
    sync::{oneshot, watch},
    time::{sleep, timeout},
};

/// The main sample and this one can straddle a restart. Only show rows
/// from the same daemon as the activity shown alongside them.
pub(crate) async fn monitor(paths: &RuntimePaths, publish: watch::Sender<ModelJobs>) {
    let mut reader = Reader::default();
    loop {
        let sample = timeout(STATUS_WAIT, reader.read(paths))
            .await
            .ok()
            .flatten()
            .map(|(daemon_pid, lines)| ModelJobs::Ready { daemon_pid, lines })
            .unwrap_or(ModelJobs::Unavailable);
        if publish.send(sample).is_err() {
            return;
        }
        sleep(Duration::from_secs(1)).await;
    }
}

#[derive(Default)]
struct Reader {
    connection: Option<(Client, u32)>,
    list: Option<ModelJobList>,
    receipts: Receipts,
}

impl Reader {
    async fn read(&mut self, paths: &RuntimePaths) -> Option<(u32, Vec<String>)> {
        let (mut client, pid) = match self.connection.take() {
            Some(pair) => pair,
            None => {
                self.list = None;
                let mut client = Client::connect(paths).await.ok()?;
                let ServerResult::Status { daemon_pid, .. } =
                    client.request(ClientAction::Status).await.ok()?
                else {
                    return None;
                };
                (client, daemon_pid)
            }
        };
        let since_revision = self.list.as_ref().map(|list| list.revision);
        let action = ClientAction::Models(Box::new(ModelCommand::Jobs { since_revision }));
        let ServerResult::Models(reply) = client.request(action).await.ok()? else {
            return None;
        };
        match *reply {
            ModelReply::Jobs(list) => self.list = Some(list),
            ModelReply::Unchanged { revision } if Some(revision) == since_revision => {}
            _ => return None,
        }
        self.connection = Some((client, pid));
        let mut jobs = status_jobs(self.list.as_ref()?);
        self.receipts.filter(&paths.config, &mut jobs).await?;
        let mut lines = status_lines(&jobs);
        for line in &mut lines {
            *line = line.replace(['\n', '\t'], " ");
        }
        Some((pid, lines))
    }
}

/// Only failed and terminal-only jobs need a filesystem check. An install
/// can finish outside the daemon, so recheck even if its revision is stable.
/// Progress on a different download must not trigger a scan on every tick.
#[derive(Default)]
struct Receipts {
    checked: Option<Checked>,
    pending: Option<oneshot::Receiver<Checked>>,
}

struct Checked {
    expires: Instant,
    failures: Vec<(ModelJob, bool)>,
}

impl Receipts {
    async fn filter(&mut self, config: &Path, jobs: &mut Vec<&ModelJob>) -> Option<()> {
        let failures = || jobs.iter().copied().filter(|job| check_location(job));
        if failures().next().is_none() {
            return Some(());
        }
        let current = |checked: &Checked| {
            Instant::now() < checked.expires
                && failures().eq(checked.failures.iter().map(|(job, _)| job))
        };
        if self.pending.is_none() && !self.checked.as_ref().is_some_and(current) {
            let (send, receive) = oneshot::channel();
            let config = config.to_owned();
            let pending = failures().cloned().collect::<Vec<_>>();
            // A stalled mount must not hold up runtime shutdown. Keep a
            // single outstanding check across socket retries and timeouts.
            let _ = std::thread::Builder::new()
                .spawn(move || {
                    let failures = pending
                        .into_iter()
                        .map(|job| {
                            let obsolete = obsolete_failure(&config, &job);
                            (job, obsolete)
                        })
                        .collect();
                    let _ = send.send(Checked {
                        expires: Instant::now() + Duration::from_secs(30),
                        failures,
                    });
                })
                .ok()?;
            self.pending = Some(receive);
        }
        if let Some(pending) = &mut self.pending {
            self.checked = pending.await.ok();
            self.pending = None;
        }
        let checked = self.checked.as_ref().filter(|checked| current(checked))?;
        jobs.retain(|job| {
            !checked
                .failures
                .iter()
                .any(|(old, obsolete)| *obsolete && old.id == job.id)
        });
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{ClientRequest, ModelJobId, ModelJobPhase, ServerResponse};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn job(phase: ModelJobPhase) -> ModelJob {
        ModelJob {
            id: ModelJobId::new(),
            model: "fixture".into(),
            name: "Test".into(),
            phase,
            message: "waiting\nfor\tfiles".into(),
            next_step: Some("resume\x1b[2J".into()),
            failure: None,
            progress: Default::default(),
            destination: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[tokio::test]
    async fn dashboard_polls_only_jobs_and_reuses_an_unchanged_revision() {
        let directory = tempfile::Builder::new()
            .prefix("quip-dashboard-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(
            directory.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let paths = RuntimePaths::new(directory.path(), directory.path()).unwrap();
        let listener = tokio::net::UnixListener::bind(paths.socket()).unwrap();
        let serve = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            for index in 0..4 {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                let result = match request.action {
                    ClientAction::Status if index == 0 => ServerResult::Status {
                        daemon_pid: 42,
                        journal_version: 1,
                        last_event: 1,
                    },
                    ClientAction::Models(command) => {
                        let ModelCommand::Jobs { since_revision } = *command else {
                            panic!("only jobs may be read");
                        };
                        assert_eq!(since_revision, (index > 1).then_some(7));
                        ServerResult::Models(Box::new(match index {
                            1 => ModelReply::Jobs(ModelJobList {
                                revision: 7,
                                jobs: vec![job(ModelJobPhase::Paused)],
                            }),
                            2 => ModelReply::Unchanged { revision: 7 },
                            _ => ModelReply::Jobs(ModelJobList {
                                revision: 8,
                                jobs: vec![],
                            }),
                        }))
                    }
                    _ => panic!("unexpected dashboard job request"),
                };
                let mut response = serde_json::to_vec(&ServerResponse {
                    version: request.version,
                    request_id: request.request_id,
                    result: Ok(result),
                })
                .unwrap();
                response.push(b'\n');
                stream.get_mut().write_all(&response).await.unwrap();
            }
        };
        let read = async {
            let mut reader = Reader::default();
            let first = reader.read(&paths).await.unwrap();
            assert_eq!(first.0, 42);
            assert!(first.1[0].starts_with("  fixture  paused"));
            assert_eq!(first.1[1], "    waiting for files");
            assert!(first.1[2].starts_with("    Next: resume"));
            assert!(first.1.iter().all(|line| !line.contains(char::is_control)));
            assert_eq!(reader.read(&paths).await, Some(first));
            assert_eq!(reader.read(&paths).await, Some((42, Vec::new())));
            assert_eq!(reader.read(&paths).await, None);
        };
        timeout(Duration::from_secs(5), async { tokio::join!(serve, read) })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn one_pending_receipt_check_survives_a_timeout_and_unrelated_progress() {
        let directory = tempfile::tempdir().unwrap();
        let failed = job(ModelJobPhase::NeedsTerminal);
        let mut downloading = job(ModelJobPhase::Downloading);
        downloading.model = "other".into();
        let (send, receive) = oneshot::channel();
        let mut receipts = Receipts {
            pending: Some(receive),
            ..Receipts::default()
        };
        let mut jobs = vec![&failed];
        assert!(
            timeout(
                Duration::from_millis(10),
                receipts.filter(directory.path(), &mut jobs)
            )
            .await
            .is_err()
        );
        assert!(
            send.send(Checked {
                expires: Instant::now() + Duration::from_secs(30),
                failures: vec![(failed.clone(), true)],
            })
            .is_ok()
        );
        for n in 1..=2 {
            downloading.progress.present_bytes = n;
            let mut jobs = vec![&failed, &downloading];
            receipts.filter(directory.path(), &mut jobs).await.unwrap();
            assert_eq!(jobs, [&downloading]);
        }
        assert!(receipts.pending.is_none());
        // Once the receipt check expires, this temporary location has no
        // installed model and the failure must become visible again.
        receipts.checked.as_mut().unwrap().expires = Instant::now();
        receipts.filter(directory.path(), &mut jobs).await.unwrap();
        assert_eq!(jobs, [&failed]);
    }
}
