//! The output spool of a detached `bash` job.
//!
//! When a call detaches, its command's output pipe goes to a small spooler
//! process, `quip __job-spool`, that appends it to a file. The daemon then
//! holds no end of the pipe, so the command keeps writing while the daemon
//! restarts, as it does at every update, and the daemon that watches the job
//! reads the end of its output from the file. The spooler holds a shared
//! lock on the file for as long as it runs. A free lock means the spooler
//! stopped writing. Only its parent can check the helper's exit status.

use super::ArtifactSink;
use quip_types::BlobRef;
use rustix::fs::{FlockOperation, flock};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::process::{Child, Command};

/// The internal command a job's spooler runs as.
pub const JOB_SPOOL_COMMAND: &str = "__job-spool";

pub(super) const CAPTURE_LIMIT_NOTE: &str =
    "The command reached its output capture limit. Its saved output may be incomplete.";

/// Internal process entry point of `quip __job-spool LIMIT`.
///
/// Copies standard input to standard output, a spool file opened for
/// appending, until end of file. Once the file holds `limit` bytes it keeps
/// reading and drops the rest, so the writer never meets a closed pipe; the
/// daemon that watches the job stops it at that limit. Report write errors
/// only after draining the pipe so a failed capture cannot break a writer.
pub fn run_job_spool(limit: u64) -> io::Result<()> {
    let input = io::stdin().as_fd().try_clone_to_owned()?;
    // A pipe that an async reader handed over may still be non-blocking.
    rustix::io::ioctl_fionbio(&input, false)?;
    let mut input = File::from(input);
    let mut output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut saved = Ok(());
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => return saved,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if saved.is_ok() {
            saved = output.metadata().and_then(|metadata| {
                let kept = limit.saturating_sub(metadata.len()).min(count as u64) as usize;
                output.write_all(&buffer[..kept])
            });
        }
    }
}

/// Start spooling a command's output into a new file at `path`: write
/// `prefix`, the output read so far, then hand `reader`, the command's
/// output pipe, to a spooler that `helper` runs. Returns the spool and the
/// spooler; with no `reader`, as when the command already closed its
/// output, there is no spooler and the spool is complete.
///
/// Nothing is handed over when this fails: `reader` is a duplicate whose
/// original stays with the caller, who must make it non-blocking again,
/// since a duplicate shares that flag. The caller removes the file.
pub(crate) fn start(
    path: &Path,
    prefix: impl FnOnce(&mut File) -> io::Result<()>,
    reader: Option<OwnedFd>,
    helper: &Path,
    limit: u64,
) -> io::Result<(Spool, Option<Child>)> {
    let mut lock = SharedLock {
        file: OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?,
        handed_over: false,
    };
    // The lock belongs to this open file, which the spooler's output shares.
    flock(&lock.file, FlockOperation::LockShared)?;
    prefix(&mut lock.file)?;
    let spool = Spool::open(path)?;
    let Some(reader) = reader else {
        return Ok((spool, None));
    };
    let output = lock.file.try_clone()?;
    rustix::io::ioctl_fionbio(&reader, false)?;
    let spooler = super::spawning::exclusive(|| {
        Command::new(helper)
            .kill_on_drop(false)
            .arg(JOB_SPOOL_COMMAND)
            .arg(limit.to_string())
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::from(reader))
            .stdout(Stdio::from(output))
            .stderr(Stdio::null())
            // Its own group: stopping the daemon's group leaves it running.
            .process_group(0)
            .spawn()
    })?;
    lock.handed_over = true;
    Ok((spool, Some(spooler)))
}

/// The shared lock that [`start`] takes on a new spool, through its own
/// descriptor of the file.
struct SharedLock {
    file: File,
    /// A spooler shares the open file and holds the lock until it exits.
    handed_over: bool,
}

impl Drop for SharedLock {
    fn drop(&mut self) {
        // Once a spooler shares the open file, an unlock here would end its
        // lock too, so the spool would look complete while it still writes.
        // Without one, unlock before closing: a process another thread is
        // starting holds a copy of this descriptor until its exec,
        // close-on-exec or not, so a close alone could leave the spool
        // incomplete for a moment.
        if !self.handed_over {
            let _ = flock(&self.file, FlockOperation::Unlock);
        }
    }
}

/// A job's output spool, as the daemon watching the job reads it.
pub struct Spool {
    path: PathBuf,
    file: std::sync::Arc<File>,
}

/// What a spool holds once its job ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpooledOutput {
    /// The newest output, at most `tail_bytes`, from a character boundary.
    pub tail: String,
    /// Every spooled byte, when the tail leaves some out.
    pub output: Option<BlobRef>,
    /// The spool reached its limit.
    pub limited: bool,
    /// What could not be read or kept, for the reader.
    pub notes: Vec<String>,
}

impl Spool {
    /// Open the spool at `path` for reading.
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_owned(),
            file: std::sync::Arc::new(File::open(path)?),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn reader(&self) -> std::sync::Arc<File> {
        self.file.clone()
    }

    /// How many bytes it holds.
    pub fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    pub fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }

    /// Whether the spooler has released its lock. A failed spooler also
    /// releases its lock, so this alone cannot establish a successful copy.
    pub fn complete(&self) -> io::Result<bool> {
        match flock(self.file.as_ref(), FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                flock(self.file.as_ref(), FlockOperation::Unlock)?;
                Ok(true)
            }
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Its captured prefix, up to `limit` bytes, and the newest `tail_bytes`
    /// of that prefix. Store the prefix in `artifacts` when the tail leaves
    /// some out or the capture reached its limit.
    pub fn output(
        &mut self,
        artifacts: &dyn ArtifactSink,
        limit: u64,
        tail_bytes: usize,
    ) -> SpooledOutput {
        let mut report = SpooledOutput::default();
        if !matches!(self.complete(), Ok(true)) {
            report.notes.push(
                "Quip could not confirm the end of the output. The saved output may be incomplete."
                    .to_owned(),
            );
        }
        let length = match self.len() {
            Ok(length) => length,
            Err(error) => {
                report
                    .notes
                    .push(format!("Its output could not be read ({error})."));
                return report;
            }
        };
        report.limited = length >= limit;
        // A short-lived command can finish before the first limit poll.
        // The helper drains excess bytes, so even an exact fit is ambiguous.
        if report.limited {
            report.notes.push(CAPTURE_LIMIT_NOTE.to_owned());
        }
        // The limit may have changed across a restart. Bound the preview
        // and the attachment to the same snapshot even if a writer remains.
        let length = length.min(limit);
        let skip = length.saturating_sub(tail_bytes as u64);
        let mut bytes = Vec::with_capacity(tail_bytes);
        let read = self
            .file
            .as_ref()
            .seek(SeekFrom::Start(skip))
            .and_then(|_| {
                self.file
                    .as_ref()
                    .take(length - skip)
                    .read_to_end(&mut bytes)
            });
        if let Err(error) = read {
            report
                .notes
                .push(format!("Its output could not be read ({error})."));
            return report;
        }
        if skip > 0 {
            let start = bytes
                .iter()
                .position(|byte| byte & 0xc0 != 0x80)
                .unwrap_or(bytes.len());
            bytes.drain(..start);
        }
        let shown = String::from_utf8(bytes);
        let whole = skip == 0 && shown.is_ok() && !report.limited;
        report.tail = match shown {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        };
        if !whole {
            let stored = self
                .file
                .as_ref()
                .seek(SeekFrom::Start(0))
                .map_err(Into::into)
                .and_then(|_| {
                    artifacts.store(
                        "application/octet-stream",
                        &mut self.file.as_ref().take(length),
                        limit,
                    )
                });
            match stored {
                Ok(reference) => report.output = Some(reference),
                Err(_) => report
                    .notes
                    .push("The full output could not be stored.".to_owned()),
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolError;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Kept(Mutex<Vec<Vec<u8>>>);

    impl ArtifactSink for Kept {
        fn store(&self, _: &str, reader: &mut dyn Read, _: u64) -> Result<BlobRef, ToolError> {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes)?;
            let mut kept = self.0.lock().unwrap();
            kept.push(bytes);
            Ok(BlobRef {
                sha256: format!("{:064x}", kept.len()),
                byte_length: kept.last().unwrap().len() as u64,
                media_type: "application/octet-stream".into(),
            })
        }

        fn open(&self, _: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
            Err(ToolError::Invalid("not kept".into()))
        }
    }

    #[test]
    fn a_spool_reports_its_tail_from_a_character_boundary_and_keeps_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.out");
        let (mut spool, spooler) = start(
            &path,
            |file| file.write_all("aé".repeat(4).as_bytes()),
            None,
            Path::new("/nonexistent"),
            1024,
        )
        .unwrap();
        assert!(spooler.is_none());
        assert!(spool.complete().unwrap());
        assert_eq!(spool.len().unwrap(), 12);
        let kept = Kept::default();
        // The whole output fits its tail, so nothing is stored.
        let whole = spool.output(&kept, 1024, 64);
        assert_eq!(whole.tail, "aé".repeat(4));
        assert_eq!((whole.output, whole.limited), (None, false));
        assert!(whole.notes.is_empty());
        // A tail that starts inside a character starts after it, and the
        // whole output is stored.
        let cut = spool.output(&kept, 1024, 4);
        assert_eq!(cut.tail, "aé");
        assert!(cut.output.is_some());
        assert_eq!(kept.0.lock().unwrap()[0], "aé".repeat(4).as_bytes());
        // At its limit the spool is marked so.
        let limited = spool.output(&kept, 12, 64);
        assert!(limited.limited && limited.output.is_some());
        assert_eq!(limited.notes, [CAPTURE_LIMIT_NOTE]);
        // A new daemon may read the same file with a lower capture limit.
        let smaller = Spool::open(&path).unwrap().output(&kept, 6, 5);
        assert_eq!(smaller.notes, [CAPTURE_LIMIT_NOTE]);
        assert_eq!(smaller.tail, "éaé");
        assert_eq!(kept.0.lock().unwrap().last().unwrap(), "aéaé".as_bytes());
    }

    #[test]
    fn a_reader_warns_while_the_spooler_still_holds_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.out");
        let mut writer = File::create(&path).unwrap();
        flock(&writer, FlockOperation::LockShared).unwrap();
        writer.write_all(b"first").unwrap();
        let kept = Kept::default();
        let mut spool = Spool::open(&path).unwrap();
        let partial = spool.output(&kept, 1024, 16);
        assert!(!partial.limited);
        assert_eq!(partial.tail, "first");
        assert!(partial.notes.iter().any(|note| note.contains("incomplete")));
        writer.write_all(b" second").unwrap();
        flock(&writer, FlockOperation::Unlock).unwrap();
        let complete = spool.output(&kept, 1024, 16);
        assert!(complete.notes.is_empty());
        assert_eq!(complete.tail, "first second");
    }

    /// A process that another thread starts while a spool is set up holds a
    /// copy of the spool file's open file description until the process
    /// execs. A duplicate descriptor stands in for that child's copy: a spool
    /// with no spooler is complete anyway.
    #[test]
    fn a_spool_without_a_spooler_is_complete_while_a_starting_process_shares_its_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.out");
        let mut shared = None;
        let (spool, spooler) = start(
            &path,
            |file| {
                shared = Some(file.try_clone()?);
                file.write_all(b"done")
            },
            None,
            Path::new("/nonexistent"),
            1024,
        )
        .unwrap();
        assert!(spooler.is_none());
        assert!(spool.complete().unwrap());
        drop(shared);
    }

    /// The same when the spooler cannot start: no spooler holds the lock, so
    /// nothing else should.
    #[tokio::test]
    async fn a_spooler_that_cannot_start_leaves_the_spool_unlocked_while_a_starting_process_shares_it()
     {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("job.out");
        let (reader, _writer) = io::pipe().unwrap();
        let mut shared = None;
        let started = start(
            &path,
            |file| {
                shared = Some(file.try_clone()?);
                Ok(())
            },
            Some(reader.into()),
            Path::new("/nonexistent"),
            1024,
        );
        assert!(started.is_err());
        assert!(Spool::open(&path).unwrap().complete().unwrap());
        drop(shared);
    }
}
