//! A second update command observes the first one. Only the owner checks,
//! builds, queues or activates. Keep output in memory for this invocation.
use super::Result;
use quip_runtime::{RuntimePaths, binding};
use std::{
    collections::VecDeque,
    fs::{self, File, TryLockError},
    io::{self, Write},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    sync::watch,
    task::JoinSet,
};

const HISTORY: usize = 1024 * 1024;
const MAX_OBSERVERS: usize = 32;
const PROGRESS: u8 = 1;
const SUCCESS: u8 = 2;
const FAILURE: u8 = 3;
const INTERRUPTED: &str = "The updater stopped before reporting its result. Run quip update again.";

#[derive(Default)]
struct History {
    output: VecDeque<u8>,
    written: u64,
    result: Option<(u8, String)>,
}

#[derive(Default)]
pub(crate) struct Progress(Option<watch::Sender<History>>);

impl Progress {
    pub(crate) fn write(&self, bytes: &[u8]) {
        let _ = io::stderr().write_all(bytes);
        self.record(bytes);
    }

    pub(crate) fn record(&self, bytes: &[u8]) {
        if let Some(tx) = &self.0 {
            tx.send_modify(|state| {
                state.written += bytes.len() as u64;
                // Make room first so wrapping a full history never grows it.
                let tail = &bytes[bytes.len().saturating_sub(HISTORY)..];
                let discard = (state.output.len() + tail.len()).saturating_sub(HISTORY);
                state.output.drain(..discard);
                state.output.extend(tail);
            });
        }
    }
}

pub(crate) enum Session {
    Owner(Owner),
    Following(UnixStream),
    Skip,
}

pub(crate) struct Owner {
    pub(crate) progress: Progress,
    server: Option<Server>,
}

struct Server {
    lock: Option<File>,
    path: Option<PathBuf>,
    socket_id: (u64, u64),
    task: tokio::task::JoinHandle<()>,
}

impl Server {
    fn unpublish(&mut self) {
        if let Some(path) = self.path.take()
            && let Ok(meta) = fs::symlink_metadata(&path)
            && meta.file_type().is_socket()
            && (meta.dev(), meta.ino()) == self.socket_id
        {
            let _ = fs::remove_file(path);
        }
        // A slow observer can still read the previous owner's result. It
        // must not keep a new caller waiting for a socket we just removed.
        if let Some(lock) = self.lock.take() {
            let _ = lock.unlock();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        self.unpublish();
    }
}

impl Owner {
    pub(crate) fn local() -> Self {
        Self {
            progress: Progress::default(),
            server: None,
        }
    }

    pub(crate) async fn finish(mut self, result: std::result::Result<&str, String>) {
        if let (Some(tx), Some(server)) = (&self.progress.0, self.server.as_mut()) {
            // Close admission before waking the listener. Existing connections
            // and those already waiting in the kernel still get the result.
            server.unpublish();
            tx.send_modify(|state| {
                state.result = Some(match result {
                    Ok(json) => (SUCCESS, json.to_owned()),
                    Err(message) => (FAILURE, message),
                });
            });
            // A terminal that stops reading cannot hold the updater open.
            let _ = tokio::time::timeout(Duration::from_secs(1), &mut server.task).await;
        }
    }
}

impl Session {
    /// Automatic launches and interactive prompts yield to the installer.
    /// A plain update command instead follows its output to completion.
    pub(crate) async fn start(paths: &RuntimePaths, follow: bool) -> io::Result<Self> {
        if !matches!(binding::check(paths), binding::BindingCheck::Bound) {
            return Ok(Self::Owner(Owner::local()));
        }
        let state = &paths.state;
        let dir = fs::metadata(state)?;
        let uid = rustix::process::geteuid().as_raw();
        if dir.uid() != uid || dir.mode() & 0o077 != 0 {
            return Ok(Self::Owner(Owner::local()));
        }
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(state.join("update-watch.lock"))?;
        let meta = lock.metadata()?;
        if !meta.is_file() || meta.uid() != uid || meta.nlink() != 1 {
            return Err(io::Error::other("invalid update observer lock"));
        }
        let path = state.join("update.sock");
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::Error(error)) => return Err(error),
            Err(TryLockError::WouldBlock) if !follow => return Ok(Self::Skip),
            Err(TryLockError::WouldBlock) => {
                // The owner may still be between acquiring the lock and binding.
                // Never start a second build if it dies during this interval.
                for _ in 0..100 {
                    match UnixStream::connect(&path).await {
                        Ok(stream) if stream.peer_cred()?.uid() == uid => {
                            return Ok(Self::Following(stream));
                        }
                        Ok(_) => return Err(io::Error::other("unexpected update owner")),
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                            ) => {}
                        Err(e) => return Err(e),
                    }
                    match lock.try_lock() {
                        Err(TryLockError::WouldBlock) => {}
                        _ => break,
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                return Err(io::Error::other(INTERRUPTED));
            }
        }
        // Only remove a stale socket, under the observer lock.
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_socket() && m.uid() == uid => fs::remove_file(&path)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(io::Error::other("unexpected file at the update socket")),
        }
        let listener = UnixListener::bind(&path)?;
        let socket = fs::symlink_metadata(&path)?;
        let (tx, rx) = watch::channel(History::default());
        let mut done = rx.clone();
        let task = tokio::spawn(async move {
            let mut observers = JoinSet::new();
            let observe = |observers: &mut JoinSet<_>, stream: UnixStream| {
                if stream.peer_cred().is_ok_and(|peer| peer.uid() == uid) {
                    observers.spawn(send(stream, rx.clone()));
                }
            };
            loop {
                tokio::select! {
                    Ok((stream, _)) = listener.accept(), if observers.len() < MAX_OBSERVERS => {
                        observe(&mut observers, stream);
                    }
                    result = done.wait_for(|state| state.result.is_some()) => {
                        if result.is_err() { return; }
                        break;
                    }
                    Some(_) = observers.join_next(), if !observers.is_empty() => {}
                }
            }
            // The reactor may not have observed a successful connect yet.
            // Drain the nonblocking accept queue directly after unlinking.
            if let Ok(listener) = listener.into_std() {
                while observers.len() < MAX_OBSERVERS
                    && let Ok((stream, _)) = listener.accept()
                {
                    if stream.set_nonblocking(true).is_ok()
                        && let Ok(stream) = UnixStream::from_std(stream)
                    {
                        observe(&mut observers, stream);
                    }
                }
            }
            while observers.join_next().await.is_some() {}
        });
        Ok(Self::Owner(Owner {
            progress: Progress(Some(tx)),
            server: Some(Server {
                lock: Some(lock),
                path: Some(path),
                socket_id: (socket.dev(), socket.ino()),
                task,
            }),
        }))
    }
}

async fn send(mut stream: UnixStream, mut rx: watch::Receiver<History>) -> io::Result<()> {
    let mut seen = 0;
    loop {
        let (chunk, result) = {
            let state = rx.borrow_and_update();
            let available = (state.written - seen).min(state.output.len() as u64) as usize;
            let chunk: Vec<u8> = state
                .output
                .range(state.output.len() - available..)
                .copied()
                .collect();
            seen = state.written;
            (chunk, state.result.clone())
        };
        if !chunk.is_empty() {
            frame(&mut stream, PROGRESS, &chunk).await?;
        }
        if let Some((kind, result)) = result {
            return frame(&mut stream, kind, result.as_bytes()).await;
        }
        tokio::select! {
            // A follower never writes. EOF also frees its slot during a quiet build.
            _ = stream.read_u8() => return Ok(()),
            changed = rx.changed() => if changed.is_err() { return Ok(()); },
        }
    }
}

async fn frame(stream: &mut UnixStream, kind: u8, bytes: &[u8]) -> io::Result<()> {
    stream.write_u8(kind).await?;
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(bytes).await
}

pub(super) async fn follow(mut stream: UnixStream, mut progress: impl Write) -> Result<String> {
    loop {
        let kind = stream.read_u8().await.map_err(|_| INTERRUPTED)?;
        let size = stream.read_u32().await.map_err(|_| INTERRUPTED)? as usize;
        if size > HISTORY {
            return Err("update output exceeded the observer limit".into());
        }
        let mut data = vec![0; size];
        stream
            .read_exact(&mut data)
            .await
            .map_err(|_| INTERRUPTED)?;
        match kind {
            PROGRESS => progress.write_all(&data)?,
            SUCCESS => return Ok(String::from_utf8(data)?),
            FAILURE => return Err(String::from_utf8(data)?.into()),
            _ => return Err("unsupported update output".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound_state() -> (tempfile::TempDir, RuntimePaths) {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        drop(quip_runtime::StateGuard::acquire(&paths).unwrap());
        (root, paths)
    }

    #[tokio::test]
    async fn an_observer_queued_before_finish_gets_the_result_even_if_accept_has_not_run() {
        let (_root, paths) = bound_state();
        let Session::Owner(owner) = Session::start(&paths, true).await.unwrap() else {
            panic!("missing owner");
        };
        owner.progress.record(b"before joining\n");
        // Connect synchronously on this single-threaded runtime so that
        // finish runs before the listener task gets its first poll.
        let stream =
            std::os::unix::net::UnixStream::connect(paths.state.join("update.sock")).unwrap();
        stream.set_nonblocking(true).unwrap();
        let stream = UnixStream::from_std(stream).unwrap();
        owner.progress.record(b"after joining\n");
        let result = r#"{"state":"up_to_date"}"#;
        owner.finish(Ok(result)).await;
        let mut output = Vec::new();
        assert_eq!(follow(stream, &mut output).await.unwrap(), result);
        assert_eq!(output, b"before joining\nafter joining\n");
    }

    #[tokio::test]
    async fn a_late_follower_gets_only_the_bounded_tail_and_the_final_json() {
        let (_root, paths) = bound_state();
        let Session::Owner(owner) = Session::start(&paths, false).await.unwrap() else {
            panic!("missing owner");
        };
        assert!(matches!(
            Session::start(&paths, false).await.unwrap(),
            Session::Skip
        ));
        owner.progress.record(&vec![b'x'; HISTORY + 1]);
        owner.progress.record(b"last");
        let Session::Following(stream) = Session::start(&paths, true).await.unwrap() else {
            panic!("manual update did not follow");
        };
        let mut output = Vec::new();
        let json = r#"{"state":"installed","version":"1.2.3"}"#;
        let ((), result) = tokio::join!(owner.finish(Ok(json)), follow(stream, &mut output));
        assert_eq!(result.unwrap(), json);
        assert_eq!(output.len(), HISTORY);
        assert!(output.ends_with(b"last"));
        assert!(!paths.state.join("update.sock").exists());
    }

    #[tokio::test]
    async fn an_interrupted_owner_reports_an_error_and_releases_the_lock() {
        let (_root, paths) = bound_state();
        let Session::Owner(owner) = Session::start(&paths, true).await.unwrap() else {
            panic!("missing owner");
        };
        let Session::Following(stream) = Session::start(&paths, true).await.unwrap() else {
            panic!("manual update did not follow");
        };
        drop(owner);
        let error = tokio::time::timeout(Duration::from_secs(5), follow(stream, io::sink()))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.to_string(), INTERRUPTED);
        assert!(matches!(
            Session::start(&paths, true).await.unwrap(),
            Session::Owner(_)
        ));
    }

    #[tokio::test]
    async fn a_waiter_can_take_over_while_the_previous_result_is_draining() {
        let (_root, paths) = bound_state();
        let Session::Owner(owner) = Session::start(&paths, true).await.unwrap() else {
            panic!("missing owner");
        };
        let Session::Following(stream) = Session::start(&paths, true).await.unwrap() else {
            panic!("missing observer");
        };
        let ((), replacement) = tokio::join!(
            biased;
            owner.finish(Ok(super::super::QUEUED_BUSY)),
            Session::start(&paths, true),
        );
        assert!(matches!(replacement.as_ref().unwrap(), Session::Owner(_)));
        assert_eq!(
            follow(stream, io::sink()).await.unwrap(),
            super::super::QUEUED_BUSY
        );
        assert!(matches!(
            Session::start(&paths, true).await.unwrap(),
            Session::Following(_)
        ));
    }

    #[tokio::test]
    async fn closing_the_owner_preserves_a_replacement_at_the_socket_path() {
        let (_root, paths) = bound_state();
        let Session::Owner(owner) = Session::start(&paths, true).await.unwrap() else {
            panic!("missing owner");
        };
        let path = paths.state.join("update.sock");
        fs::remove_file(&path).unwrap();
        fs::write(&path, "unrelated file").unwrap();
        drop(owner);
        assert_eq!(fs::read_to_string(&path).unwrap(), "unrelated file");
        assert!(Session::start(&paths, true).await.is_err());
    }
}
