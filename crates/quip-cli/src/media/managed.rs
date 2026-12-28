//! Discovery is cheap. A private service starts only for an explicit
//! generation request, and leaves with its chat's MCP server.
use super::{Kind, Request, Result, Service, files, image_setup, install_music};
use quip_models::download::DownloadCancellation;
use quip_types::{JobId, MediaKind, MediaProgress};
use serde_json::Value;
use std::{
    fs::File,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    process::Child,
    sync::{Mutex, watch},
    time::{Instant, sleep, timeout_at},
};

tokio::task_local! {
    pub(super) static REPORT: watch::Sender<MediaProgress>;
}

pub(super) fn progress(stage: &'static str, downloaded: u64, total: Option<u64>) {
    reporter(stage, total)(downloaded);
}

// Capture the destination before moving verification to the blocking pool.
pub(super) fn reporter(stage: &'static str, total: Option<u64>) -> impl Fn(u64) {
    let sender = REPORT.try_with(Clone::clone).ok();
    move |downloaded| {
        if let Some(tx) = &sender {
            tx.send_modify(|status| {
                status.stage = stage.into();
                status.downloaded = downloaded;
                status.total = total;
            });
        }
    }
}

pub(crate) fn install(
    root: PathBuf,
    kind: MediaKind,
    tx: watch::Sender<MediaProgress>,
) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> {
    Box::pin(REPORT.scope(tx, async move {
        match kind {
            MediaKind::Image => {
                let token = DownloadCancellation::new();
                let _guard = token.clone().drop_guard();
                if image_setup::install_runtime(&root, &token).await.is_err() {
                    return false;
                }
                image_setup::install(&root.join("models"), &token)
                    .await
                    .is_ok()
            }
            MediaKind::Music => install_music::install(&root).await.is_ok(),
        }
    }))
}

struct Running {
    child: Child,
    _lock: File,
    service: Service,
}

// Wait in bounded increments so a slow cold start never exhausts one MCP
// call's deadline. The prompt stays here until the first submission.
struct Starting {
    id: JobId,
    request: Request,
    deadline: Instant,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    starting: Option<Starting>,
}

pub(super) struct Managed {
    pub(super) kind: Kind,
    root: PathBuf,
    state: Mutex<State>,
}

const LOST: &str =
    "The local media service stopped. Check the saved files before requesting another generation.";
const BUSY: &str = "Another chat is using this local generator. Wait for its service to close before trying again.";

impl Managed {
    pub(super) fn new(output: &Path, kind: Kind) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::current_dir().map_err(|_| LOST)?;
        let meta = root.metadata().map_err(|_| LOST)?;
        if meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
            || output.file_name().is_none_or(|s| s != "output")
            || output
                .parent()
                .and_then(|dir| dir.canonicalize().ok())
                .as_ref()
                != Some(&root)
        {
            return Err("Managed media requires its private installation directory.");
        }
        Ok(Self {
            kind,
            root,
            state: Mutex::default(),
        })
    }

    fn launch(&self) -> Result<Running> {
        use std::os::unix::fs::OpenOptionsExt;
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(self.root.join(".service.lock"))
            .map_err(|_| LOST)?;
        lock.try_lock().map_err(|_| BUSY)?;
        // Use a fresh loopback port. Never attach to an existing service.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| LOST)?;
        let port = listener.local_addr().map_err(|_| LOST)?.port();
        let mut command = match self.kind {
            Kind::Image => image_setup::command(&self.root, port),
            Kind::Music => install_music::command(&self.root, port),
        };
        let service = Service::new(port)?;
        drop(listener);
        let child = command.spawn().map_err(|_| LOST)?;
        Ok(Running {
            child,
            _lock: lock,
            service,
        })
    }

    pub(super) async fn submit(&self, dir: &Path, request: Request) -> Result<Vec<Value>> {
        let mut state = self.state.lock().await;
        if let Some(pending) = &state.starting {
            if pending.deadline > Instant::now() {
                return Err("A request is starting. Use media_result with the previous job ID.");
            }
            // A previous startup expired without a final poll.
            *state = State::default();
        }
        if state.running.as_mut().is_some_and(|s| s.live().is_err()) {
            state.running = None;
        }
        if state.running.is_none() {
            state.running = Some(self.launch()?);
        }
        let id = JobId::new();
        state.starting = Some(Starting {
            id,
            request,
            deadline: Instant::now() + Duration::from_secs(600),
        });
        self.advance(dir, &mut state).await
    }

    pub(super) async fn resume(&self, dir: &Path, id: JobId) -> Result<Vec<Value>> {
        let mut state = self.state.lock().await;
        if state.starting.as_ref().is_some_and(|p| p.id == id) {
            return self.advance(dir, &mut state).await;
        }
        let job = files::lookup(dir, id)?;
        if job.kind != self.kind {
            return Err(LOST);
        }
        if let Some(blocks) = files::cached(dir, id, job.kind)? {
            return Ok(blocks);
        }
        let running = state.running.as_mut().ok_or(LOST)?;
        running.live()?;
        if running.service.port != job.port {
            return Err(LOST);
        }
        super::collect(dir, &running.service, id, &job).await
    }

    // The port cannot stay reserved while the service binds. Check the
    // installation directory in its startup metadata before sending a prompt.
    fn ready(&self, info: &Value) -> Result<bool> {
        match self.kind {
            Kind::Image => {
                let system = &info["system"];
                let here = system["argv"].as_array().is_some_and(|args| {
                    args.windows(2).any(|pair| {
                        pair[0] == "--base-directory"
                            && pair[1].as_str().map(Path::new) == Some(self.root.as_path())
                    })
                });
                if !here || system["comfyui_version"] != "0.50.0" || !info["devices"].is_array() {
                    return Err(LOST);
                }
                Ok(true)
            }
            Kind::Music => {
                if info["models_root"].as_str().map(Path::new)
                    != Some(self.root.join("models").as_path())
                    || info["readiness"] == "failed"
                {
                    return Err(LOST);
                }
                Ok(info["readiness"] == "ready")
            }
        }
    }

    async fn advance(&self, dir: &Path, state: &mut State) -> Result<Vec<Value>> {
        let running = state.running.as_mut().ok_or(LOST)?;
        let pending = state.starting.as_ref().ok_or(LOST)?;
        let until = pending
            .deadline
            .min(Instant::now() + Duration::from_secs(15));
        let ready = async {
            loop {
                running.live()?;
                let endpoint = match self.kind {
                    Kind::Image => "/system_stats",
                    Kind::Music => "/api/startup",
                };
                if let Ok(info) = running.service.get(endpoint).await
                    && self.ready(&info)?
                {
                    return running.live();
                }
                sleep(Duration::from_secs(1)).await;
            }
        };
        match timeout_at(until, ready).await {
            Err(_) if Instant::now() < pending.deadline => return Ok(super::pending(pending.id)),
            Ok(Ok(())) if Instant::now() < pending.deadline => (),
            _ => {
                *state = State::default();
                return Err(
                    "The local generator could not start. Check device support and available memory.",
                );
            }
        }
        // Consume before the first POST. A retry cannot submit a second job.
        let pending = state.starting.take().ok_or(LOST)?;
        super::submit(dir, &running.service, pending.request, pending.id).await
    }
}

impl Running {
    fn live(&mut self) -> Result<()> {
        if self.child.try_wait().is_ok_and(|s| s.is_none()) {
            Ok(())
        } else {
            Err(LOST)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn readiness_checks_each_installation_before_submission() {
        let mut managed = Managed {
            kind: Kind::Image,
            root: "/private/local".into(),
            state: Mutex::default(),
        };
        let mut info = json!({"system":{"comfyui_version":"0.50.0","argv":["main.py","--base-directory","/private/local"]},"devices":[]});
        assert!(managed.ready(&info).unwrap());
        info["system"]["argv"][2] = json!("/wrong");
        assert!(managed.ready(&info).is_err());
        managed.kind = Kind::Music;
        assert!(managed.ready(&info).is_err());
        let mut info = json!({"models_root":"/private/local/models","readiness":"warming"});
        assert!(!managed.ready(&info).unwrap());
        info["readiness"] = json!("ready");
        assert!(managed.ready(&info).unwrap());
        info["models_root"] = json!("/wrong/models");
        assert!(managed.ready(&info).is_err());
    }

    #[tokio::test]
    async fn cold_start_submits_once_and_reopens_cached_pixels_after_restart() {
        use quip_models::test_http::{Action, Server};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let ready = json!({"system":{"comfyui_version":"0.50.0","argv":["main.py","--base-directory",root]},"devices":[]});
        let server = Server::start(move |request| match request.path() {
            "/system_stats" => Action::json(200, ready.to_string()),
            "/prompt" => {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                Action::json(
                    200,
                    json!({"prompt_id":body["prompt_id"],"node_errors":{}}).to_string(),
                )
            }
            _ => Action::status(404),
        })
        .await;
        let running = || Running {
            child: install_music::private(&root, Path::new("/bin/sleep"))
                .arg("30")
                .spawn()
                .unwrap(),
            _lock: File::open(&root).unwrap(),
            service: Service::new(server.addr.port()).unwrap(),
        };
        let starting = |deadline| {
            let id = JobId::new().to_string();
            let body =
                super::super::comfy::request(&id, json!({"prompt":"blue sky"}), None).unwrap();
            Starting {
                id: JobId::new(),
                request: Request::Image { id, body },
                deadline,
            }
        };
        let startup = starting(Instant::now() + Duration::from_secs(600));
        let id = startup.id;
        let mut managed = Managed {
            kind: Kind::Image,
            root: root.clone(),
            state: Mutex::new(State {
                running: Some(running()),
                starting: Some(startup),
            }),
        };
        let pending = managed.resume(&root, id).await.unwrap();
        assert_eq!(pending, super::super::pending(id));
        assert!(managed.state.get_mut().starting.is_none());
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(4, 3)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let blocks = files::save(&root, id, Kind::Image, png.get_ref()).unwrap();
        let state = managed.state.get_mut();
        state.running.take().unwrap().child.kill().await.unwrap();
        assert_eq!(managed.resume(&root, id).await.unwrap(), blocks);
        assert_eq!(server.count(|r| r.method == "POST"), 1);

        // A poll after expiry must neither submit nor hold the service lock.
        let expired = starting(Instant::now());
        let stale = expired.id;
        *managed.state.get_mut() = State {
            running: Some(running()),
            starting: Some(expired),
        };
        assert!(managed.resume(&root, stale).await.is_err());
        assert!(managed.state.get_mut().running.is_none());
        assert!(managed.state.get_mut().starting.is_none());
        assert_eq!(server.count(|r| r.method == "POST"), 1);
    }
}
