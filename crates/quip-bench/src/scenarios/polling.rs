//! Resume a session while sixteen clients poll its metadata. The probe
//! connection measures a plain session read alongside the regular ticks.

use super::{Bench, Case, Collected, PREDICATE_TIMEOUT, Recorder, attach, millis};
use crate::{Error, report::Measurement};
use quip_runtime::Client;
use quip_types::{BranchId, ClientAction, ServerResult, SessionId, UsageCursor};
use serde_json::json;
use std::time::{Duration, Instant};
use tokio::{sync::watch, task::JoinSet, time::MissedTickBehavior};

const CLIENTS: usize = 16;
const PERIOD: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
enum Reader {
    Activity {
        branch: BranchId,
        after: Option<UsageCursor>,
    },
    Session,
}

impl Reader {
    /// Time just the metadata request. The remainder of an idle refresh
    /// contributes load, but is outside the per-request measurement.
    async fn tick(&mut self, client: &mut Client, session_id: SessionId) -> Result<f64, Error> {
        match self {
            Self::Session => {
                let start = Instant::now();
                let reply = client
                    .request(ClientAction::GetSession { session_id })
                    .await?;
                let ms = millis(start, Instant::now());
                if !matches!(reply, ServerResult::Session(session) if session.id == session_id) {
                    return Err(Error::Fixture("unexpected session probe reply".into()));
                }
                Ok(ms)
            }
            Self::Activity { branch, after } => {
                let branch_id = *branch;
                let activity = ClientAction::GetSessionActivity {
                    checkout: false,
                    session_id,
                    branch_id,
                    after: *after,
                };
                let start = Instant::now();
                let reply = client.request(activity).await?;
                let ms = millis(start, Instant::now());
                let ServerResult::SessionActivity {
                    cursor,
                    recount: false,
                    ..
                } = reply
                else {
                    return Err(Error::Fixture("usage changed during an idle poll".into()));
                };
                *after = Some(cursor);
                client
                    .request(ClientAction::GetBranch { branch_id })
                    .await?;
                client
                    .request(ClientAction::GetActiveRun { session_id })
                    .await?;
                client
                    .request(ClientAction::GetMailboxSummary {
                        session_id,
                        gent_secrets: false,
                    })
                    .await?;
                Ok(ms)
            }
        }
    }
}

async fn sample(
    mut client: Client,
    mut reader: Reader,
    session_id: SessionId,
    mut stop: watch::Receiver<bool>,
) -> Result<Vec<f64>, Error> {
    let mut interval = tokio::time::interval(PERIOD);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut samples = Vec::new();
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => return Ok(samples),
            _ = interval.tick() => {}
        }
        let ms = tokio::time::timeout(PREDICATE_TIMEOUT, reader.tick(&mut client, session_id))
            .await
            .map_err(|_| Error::Fixture("metadata poll timed out".into()))??;
        samples.push(ms);
    }
}

fn measure(bench: &Bench, case: &Case, recorder: &Recorder) -> Result<Collected, Error> {
    let branch = bench.session(bench.target)?.active_branch;
    let mut clients = Vec::new();
    for index in 0..=CLIENTS {
        let mut client = bench.connect()?;
        let mut reader = if index == CLIENTS {
            Reader::Session
        } else {
            Reader::Activity {
                branch,
                after: None,
            }
        };
        // Prime every connection and establish the usage cursors first.
        bench.block_on(async {
            tokio::time::timeout(PREDICATE_TIMEOUT, reader.tick(&mut client, bench.target))
                .await
                .map_err(|_| Error::Fixture("poll setup timed out".into()))?
        })?;
        clients.push((index, client, reader));
    }

    let (stop, signal) = watch::channel(false);
    let mut tasks = JoinSet::new();
    let id = bench.target;
    bench.block_on(async {
        for (index, client, reader) in clients {
            let receiver = signal.clone();
            tasks.spawn(async move { (index, sample(client, reader, id, receiver).await) });
        }
    });
    let mut result = attach::run(bench, case, recorder);
    stop.send_replace(true);
    let mut session = Vec::new();
    let mut activity = Vec::new();
    while let Some(outcome) = bench.block_on(tasks.join_next()) {
        let (index, samples) = outcome.map_err(|e| Error::Fixture(format!("poll worker: {e}")))?;
        let samples = samples?;
        if samples.is_empty() {
            return Err(Error::Fixture(format!("no polls from client {index}")));
        }
        let (name, values) = if index == CLIENTS {
            ("get_session", &mut session)
        } else {
            ("get_session_activity", &mut activity)
        };
        result
            .rows
            .push(json!({"client":index, "request":name, "samples_ms":samples}));
        values.extend(samples);
    }
    for (name, samples) in [
        ("load.get_session", session),
        ("load.get_session_activity", activity),
    ] {
        result
            .extra
            .push(Measurement::from_samples(name, "ms", &samples, None));
    }
    Ok(result)
}

pub(super) fn run(bench: &Bench, case: &Case, recorder: &Recorder) -> Collected {
    measure(bench, case, recorder).unwrap_or_else(|error| {
        let mut result = Collected::new("ms");
        result.problem(format!("{}: {error}", case.id));
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::JournalDaemon;
    use quip_runtime::RuntimePaths;
    use quip_test_support::dirs::RuntimeDirs;
    use quip_types::{Command, CommandRequest};

    #[test]
    fn polling_reuses_the_cursor_and_stops_between_ticks() {
        let dirs = RuntimeDirs::new("poll");
        let paths = RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
        let _daemon = JournalDaemon::start(paths.clone()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut client = Client::connect(&paths).await.unwrap();
            let id = SessionId::new();
            let branch = BranchId::new();
            let request = CommandRequest::new(Command::CreateSession {
                id,
                branch_id: branch,
                parent_id: None,
                cwd: dirs.cwd.to_string_lossy().into_owned(),
                name: "Poll".into(),
                environment: None,
                tools: None,
            });
            client
                .request(ClientAction::Execute(Box::new(request)))
                .await
                .unwrap();
            let mut activity = Reader::Activity {
                branch,
                after: None,
            };
            for _ in 0..2 {
                assert!(activity.tick(&mut client, id).await.unwrap().is_finite());
                assert!(matches!(activity, Reader::Activity { after: Some(_), .. }));
            }
            assert!(
                Reader::Session
                    .tick(&mut client, id)
                    .await
                    .unwrap()
                    .is_finite()
            );
            let (stop, signal) = watch::channel(false);
            stop.send_replace(true);
            assert!(
                sample(client, activity, id, signal)
                    .await
                    .unwrap()
                    .is_empty()
            );
        });
    }
}
