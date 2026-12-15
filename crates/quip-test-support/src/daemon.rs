//! In-process daemon with an explicit readiness handshake and bounded shutdown.
use crate::bounded::bounded;
use quip_runtime::{Client, RuntimePaths, ServeOptions, serve_with_options};
use quip_types::{ClientAction, ServerResult};
use tokio::{sync::oneshot, task::JoinHandle};

/// The caller owns the directories so they survive a restart.
pub struct DaemonFixture {
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<quip_runtime::Result<()>>,
}

impl DaemonFixture {
    /// Start with no engine or real provider and check the client socket.
    pub async fn start(paths: &RuntimePaths) -> (Self, Client) {
        Self::start_with_execution(paths, None).await
    }

    /// Start with the supplied fixture execution policy, keeping the same
    /// readiness and shutdown checks as [`Self::start`].
    pub async fn start_with_execution(
        paths: &RuntimePaths,
        execution: Option<quip_runtime::ExecutionConfig>,
    ) -> (Self, Client) {
        let (shutdown, stopped) = oneshot::channel();
        let (ready, started) = oneshot::channel();
        let options = ServeOptions {
            execution,
            on_ready: Some(Box::new(move |_| {
                let _ = ready.send(());
                Ok(())
            })),
            ..ServeOptions::default()
        };
        let task = tokio::spawn(serve_with_options(paths.clone(), options, async {
            let _ = stopped.await;
        }));
        if bounded(started).await.is_err() {
            panic!("daemon failed before readiness: {:?}", bounded(task).await);
        }
        let mut client = bounded(Client::connect(paths)).await.unwrap();
        assert!(matches!(
            ask(&mut client, ClientAction::Status).await,
            ServerResult::Status { .. }
        ));
        (Self { shutdown, task }, client)
    }

    /// Stop and check the daemon task. Dropping the sender also ends its wait.
    pub async fn stop(self) {
        self.shutdown.send(()).expect("daemon still running");
        bounded(self.task).await.unwrap().unwrap();
    }
}

/// Require one successful response within the fixture timeout.
pub async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    bounded(client.request(action)).await.unwrap()
}
