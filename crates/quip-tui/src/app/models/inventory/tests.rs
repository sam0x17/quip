use super::*;
use crate::{
    app::{
        models::tests::{curated, managed_panel},
        tests::panel_text,
    },
    network::{ConnectionView, Update},
};
use quip_runtime::daemon_state::DaemonTransition;
use quip_types::{ClientRequest, ErrorCode, ProtocolError, ServerResponse};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

#[derive(Default)]
struct Local(AtomicUsize);

impl Source for Local {
    fn open(&self, _: &RuntimePaths) -> Result<crate::settings::Snapshot, String> {
        panic!("opening settings is not an inventory read")
    }

    fn catalog_commands(&self) -> Option<fn(&RuntimePaths, &mut ModelCatalog)> {
        Some(|_, _| panic!("must never decorate remote rows"))
    }

    fn model_catalog(&self, _: &RuntimePaths) -> Answer {
        self.0.fetch_add(1, Ordering::SeqCst);
        Some(ModelCatalog::ExternalEndpoint)
    }
}

fn remote() -> (tempfile::TempDir, RuntimePaths, UnixListener) {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = RuntimePaths::new(dir.path(), dir.path()).unwrap();
    paths.remote = true;
    let listener = UnixListener::bind(paths.socket()).unwrap();
    (dir, paths, listener)
}

async fn respond(listener: &UnixListener, result: Result<ServerResult, ProtocolError>) {
    tokio::time::timeout(Duration::from_secs(5), serve(listener, result))
        .await
        .unwrap()
}

async fn serve(listener: &UnixListener, result: Result<ServerResult, ProtocolError>) {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut line = String::new();
    socket.read_line(&mut line).await.unwrap();
    let mut req: ClientRequest = serde_json::from_str(&line).unwrap();
    if let ClientAction::Lifecycle(quip_types::LifecycleCommand::Inspect) = req.action {
        let root = listener
            .local_addr()
            .unwrap()
            .as_pathname()
            .unwrap()
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap();
        let message = ServerResponse {
            request_id: req.request_id,
            version: req.version,
            result: Ok(ServerResult::Lifecycle(quip_types::LifecycleStatus {
                identity: quip_types::DaemonIdentity {
                    instance_id: quip_types::CommandId::new(),
                    pid: std::process::id(),
                    state_dir: root.clone(),
                    config_dir: root,
                    executable: "/fixture/quip".into(),
                    service_id: None,
                },
                generation: 0,
                admission_open: true,
                operation: None,
                settings: None,
                goals_paused_at_startup: 0,
                update_busy: false,
            })),
        };
        let data = serde_json::to_string(&message).unwrap();
        socket
            .get_mut()
            .write_all(format!("{data}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        socket.read_line(&mut line).await.unwrap();
        req = serde_json::from_str(&line).unwrap();
    }
    assert!(matches!(req.action, ClientAction::Models(cmd) if *cmd == ModelCommand::Inventory));
    let message = ServerResponse {
        request_id: req.request_id,
        version: req.version,
        result,
    };
    let data = serde_json::to_string(&message).unwrap();
    assert!(!data.contains("quip setup"));
    assert!(!data.contains("quip model download"));
    socket
        .get_mut()
        .write_all(format!("{data}\n").as_bytes())
        .await
        .unwrap();
}

fn answer() -> ServerResult {
    let value = curated(CatalogModelState::NotDownloaded);
    ServerResult::Models(Box::new(ModelReply::Inventory(Some(Box::new(value)))))
}

#[tokio::test]
async fn remote_inventory_uses_the_host_even_with_a_local_source_and_never_falls_back() {
    let (_dir, paths, listener) = remote();
    let local = Arc::new(Local::default());
    let query = || start(paths.clone(), Some(local.clone())).unwrap();
    let read = query();
    respond(&listener, Ok(answer())).await;
    let Some(ModelCatalog::Managed(catalog)) = read.await.unwrap() else {
        panic!()
    };
    assert_eq!(catalog.models.len(), 2);
    for row in catalog.models {
        assert!(row.download.is_empty() && row.setup.is_empty());
        assert!(row.install.destination.is_none());
    }
    let read = query();
    respond(
        &listener,
        Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "the daemon cannot read this request: unknown variant `inventory`",
        )),
    )
    .await;
    assert!(read.await.is_err());
    assert_eq!(local.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn reconnect_discards_prior_inventory_and_rereads_the_open_picker() {
    let (_dir, paths, listener) = remote();
    let mut app = managed_panel(CatalogModelState::Installed);
    app.open_panel(super::super::Focus::List, "");
    app.paths = Some(paths);
    let (late, rx) = oneshot::channel();
    app.models.catalog.reading = Some(rx);
    app.update(Update::Connection(Some(ConnectionView {
        transition: DaemonTransition::NoService,
        since_ms: 0,
        draining: false,
        verification: Default::default(),
    })));
    assert!(late.send(None).is_err());
    assert!(app.models.catalog.latest.is_none());
    assert!(!panel_text(&app, 110).contains("Installed"));
    app.update(Update::Connection(None));
    assert!(app.model_catalog_reading());
    respond(&listener, Ok(answer())).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !app.poll_model_catalog() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(panel_text(&app, 110).contains("Available"));
}

#[tokio::test]
async fn a_job_ending_mid_read_replaces_the_stale_result_with_one_new_read() {
    let (_dir, paths, listener) = remote();
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.open_panel(super::super::Focus::List, "");
    app.paths = Some(paths);
    let (late, rx) = oneshot::channel();
    app.models.catalog.reading = Some(rx);
    let finished = super::super::install::tests::job(
        quip_types::ModelJobId::new(),
        quip_types::ModelJobPhase::Installed,
    );
    let poll = || crate::network::ModelJobsUpdate::Jobs(vec![finished.clone()]);
    app.model_jobs_update(poll());
    late.send(Some(ModelCatalog::ExternalEndpoint)).unwrap();
    assert!(app.poll_model_catalog());
    assert!(app.model_catalog_reading());
    assert_ne!(
        app.models.catalog.latest,
        Some(Some(ModelCatalog::ExternalEndpoint))
    );
    respond(&listener, Ok(answer())).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !app.poll_model_catalog() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!app.model_catalog_reading());
    app.model_jobs_update(poll());
    assert!(
        !app.model_catalog_reading(),
        "a repeated listing is unchanged"
    );
    assert!(panel_text(&app, 110).contains("Available"));
}

#[tokio::test]
async fn only_an_older_local_service_allows_a_disk_inventory() {
    let (_dir, mut paths, listener) = remote();
    paths.remote = false;
    let local = Arc::new(Local::default());
    let query = || start(paths.clone(), Some(local.clone())).unwrap();
    let busy = query();
    respond(
        &listener,
        Err(ProtocolError::new(ErrorCode::Conflict, "busy")),
    )
    .await;
    assert!(busy.await.is_err());
    assert_eq!(local.0.load(Ordering::SeqCst), 0);
    let fallback = query();
    respond(
        &listener,
        Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            "the daemon cannot read this request: unknown variant `inventory`",
        )),
    )
    .await;
    assert_eq!(
        fallback.await.unwrap(),
        Some(ModelCatalog::ExternalEndpoint)
    );
    assert_eq!(local.0.load(Ordering::SeqCst), 1);
}

#[test]
fn inventory_rows_need_unique_plain_ids_and_safe_display_text() {
    let mut catalog = curated(CatalogModelState::NotDownloaded);
    let ModelCatalog::Managed(c) = &mut catalog else {
        panic!()
    };
    c.models[0].name = "name\x1b[2J".into();
    assert!(prepare(&mut catalog, true));
    let ModelCatalog::Managed(c) = &mut catalog else {
        panic!()
    };
    assert!(!c.models[0].name.contains('\x1b'));
    c.models[0].id = c.models[1].id.clone();
    assert!(!prepare(&mut catalog, true));
    let ModelCatalog::Managed(c) = &mut catalog else {
        panic!()
    };
    c.models[0].id = "model --config-dir anything".into();
    assert!(!prepare(&mut catalog, true));
}
