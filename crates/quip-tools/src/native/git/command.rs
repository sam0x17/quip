use super::{
    Cancellation, GitWorktree, ToolContext, ToolError, ToolResult, check_cancelled, entry_exists,
    invalid, validate_oid,
};
use crate::native::{
    spawning,
    tool_process::{MARKER, ToolGroup},
};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs, io,
    io::Read,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    time::{Instant, sleep_until},
};

pub(super) struct Checkout {
    pub(super) root: PathBuf,
    git_dir: PathBuf,
    pub(super) common_dir: PathBuf,
}

pub(super) struct Git {
    program: PathBuf,
    context: ToolContext,
    cancellation: Cancellation,
    deadline: Instant,
}

impl Git {
    pub(super) fn new(
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<Self, ToolError> {
        context.validate()?;
        check_cancelled(&cancellation)?;
        let path = context
            .environment
            .iter()
            .find(|(key, _)| key == "PATH")
            .ok_or_else(|| invalid("Git requires PATH in the chat environment"))?;
        let program = env::split_paths(&path.1)
            .map(|path| context.cwd.join(path).join("git"))
            .find(|path| {
                path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
            })
            .ok_or_else(|| invalid("Git was not found on the chat's PATH"))?;
        let program = fs::canonicalize(program)?;
        let mut context = context.clone();
        context.environment.retain(|(name, _)| {
            let bytes = name.as_bytes();
            !bytes.starts_with(b"GIT_") || name == "GIT_CONFIG_NOSYSTEM"
        });
        context.environment.extend([
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
            ("GIT_OPTIONAL_LOCKS".into(), "0".into()),
            ("GIT_NO_REPLACE_OBJECTS".into(), "1".into()),
        ]);
        let deadline = Instant::now()
            .checked_add(context.limits.max_execution_time)
            .ok_or_else(|| invalid("Git execution timeout is too large"))?;
        Ok(Self {
            program,
            context,
            cancellation,
            deadline,
        })
    }

    pub(super) async fn within_deadline<T>(
        &self,
        future: impl Future<Output = T>,
    ) -> Result<T, ToolError> {
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => Err(ToolError::Cancelled),
            _ = sleep_until(self.deadline) => Err(io::Error::new(io::ErrorKind::TimedOut, "Git operation timed out").into()),
            result = future => Ok(result),
        }
    }

    fn argv(&self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Vec<OsString> {
        ["-c", "core.fsmonitor=false"]
            .into_iter()
            .map(OsString::from)
            .chain(args.into_iter().map(|arg| arg.as_ref().to_owned()))
            .collect()
    }

    fn start_query(
        &self,
        cwd: &Path,
        args: &[&str],
    ) -> io::Result<(tokio::process::Child, ToolGroup)> {
        let mut command = Command::new(&self.program);
        command
            .args(self.argv(args))
            .current_dir(cwd)
            .env_clear()
            .envs(
                self.context
                    .environment
                    .iter()
                    .map(|(key, value)| (key, value)),
            )
            .env("PWD", cwd)
            .env(MARKER, "1")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        spawning::exclusive(|| {
            let child = command.spawn()?;
            let group = ToolGroup::register(
                child
                    .id()
                    .ok_or_else(|| io::Error::other("Git returned no process ID"))?,
            );
            Ok((child, group))
        })
    }

    async fn query(&self, cwd: &Path, args: &[&str]) -> Result<(ExitStatus, Vec<u8>), ToolError> {
        const MAX_QUERY_BYTES: u64 = 64 * 1024;
        self.query_bounded(cwd, args, MAX_QUERY_BYTES)
            .await?
            .ok_or_else(|| invalid("Git query exceeded its output limit"))
    }

    async fn query_bounded(
        &self,
        cwd: &Path,
        args: &[&str],
        limit: u64,
    ) -> Result<Option<(ExitStatus, Vec<u8>)>, ToolError> {
        self.within_deadline(async {
            let (mut process, _group) = self.start_query(cwd, args)?;
            let stdout = process.stdout.take().expect("piped git stdout");
            let mut data = Vec::new();
            stdout
                .take(limit.saturating_add(1))
                .read_to_end(&mut data)
                .await?;
            if data.len() as u64 > limit {
                // Discard the partial result. Output beyond the cap is never stored.
                return Ok(None);
            }
            Ok(Some((process.wait().await?, data)))
        })
        .await?
    }

    pub(super) async fn result_output(
        &self,
        checkout: &Checkout,
        args: &[&str],
        limit: u64,
    ) -> Result<Option<Vec<u8>>, ToolError> {
        match self.query_bounded(&checkout.root, args, limit).await? {
            Some((status, data)) if status.success() => Ok(Some(data)),
            Some(_) => Err(invalid("Git could not read the committed worktree changes")),
            None => Ok(None),
        }
    }

    async fn read(&self, cwd: &Path, args: &[&str]) -> Result<Vec<u8>, ToolError> {
        let (status, mut data) = self.query(cwd, args).await?;
        if !status.success() || data.pop() != Some(b'\n') || data.is_empty() || data.contains(&0) {
            return Err(invalid(format!(
                "Git {} could not resolve the checkout",
                args[0]
            )));
        }
        Ok(data)
    }

    async fn checkout(&self, cwd: &Path) -> Result<Checkout, ToolError> {
        let mut paths = Vec::new();
        for option in ["--show-toplevel", "--git-dir", "--git-common-dir"] {
            let bytes = self
                .read(cwd, &["rev-parse", "--path-format=absolute", option])
                .await?;
            let path = PathBuf::from(OsString::from_vec(bytes));
            if !path.is_absolute() {
                return Err(invalid("Git returned a relative checkout path"));
            }
            paths.push(fs::canonicalize(path)?);
        }
        let [root, git_dir, common_dir]: [PathBuf; 3] = paths.try_into().expect("three Git paths");
        if !fs::canonicalize(cwd)?.starts_with(&root) {
            return Err(invalid(
                "Git worktree root does not contain the working directory",
            ));
        }
        Ok(Checkout {
            root,
            git_dir,
            common_dir,
        })
    }

    pub(super) async fn parent(&self) -> Result<Checkout, ToolError> {
        self.checkout(&self.context.cwd).await
    }

    pub(super) async fn child(
        &self,
        parent: &Checkout,
        worktree: &GitWorktree,
    ) -> Result<Checkout, ToolError> {
        let checkout = self.registered_worktree(worktree).await?;
        if checkout.git_dir == parent.git_dir || checkout.common_dir != parent.common_dir {
            return Err(invalid(
                "recorded child is not a separate worktree of the parent repository",
            ));
        }
        Ok(checkout)
    }

    pub(super) async fn registered_worktree(
        &self,
        worktree: &GitWorktree,
    ) -> Result<Checkout, ToolError> {
        if fs::canonicalize(&worktree.directory)? != worktree.directory {
            return Err(invalid(
                "recorded worktree directory is no longer canonical",
            ));
        }
        let checkout = self.checkout(&worktree.directory).await?;
        if checkout.root != worktree.directory
            || checkout.git_dir.parent() != Some(&checkout.common_dir.join("worktrees"))
        {
            return Err(invalid("recorded child is not a registered Git worktree"));
        }
        let mut pointer = Vec::new();
        const MAX_POINTER_BYTES: u64 = 16 * 1024;
        fs::File::open(checkout.git_dir.join("gitdir"))?
            .take(MAX_POINTER_BYTES + 1)
            .read_to_end(&mut pointer)?;
        if pointer.len() as u64 > MAX_POINTER_BYTES
            || pointer.pop() != Some(b'\n')
            || pointer.is_empty()
            || pointer.contains(&0)
        {
            return Err(invalid("Git worktree registration is malformed"));
        }
        let expected = checkout.root.join(".git");
        let registered = checkout.git_dir.join(OsString::from_vec(pointer));
        if !fs::symlink_metadata(&expected)?.is_file() || fs::canonicalize(registered)? != expected
        {
            return Err(invalid(
                "Git worktree registration no longer points to the child",
            ));
        }
        Ok(checkout)
    }

    pub(super) async fn head_commit(&self, cwd: &Path) -> Result<String, ToolError> {
        let commit = self
            .read(cwd, &["rev-parse", "--verify", "HEAD^{commit}"])
            .await?;
        let commit =
            String::from_utf8(commit).map_err(|_| invalid("Git returned an invalid object ID"))?;
        validate_oid(&commit)?;
        Ok(commit)
    }

    pub(super) async fn commit_at(&self, cwd: &Path, expected: &str) -> Result<(), ToolError> {
        validate_oid(expected)?;
        if self.head_commit(cwd).await? != expected {
            return Err(invalid("checkout no longer matches the recorded commit"));
        }
        Ok(())
    }

    pub(super) async fn branch_at(
        &self,
        cwd: &Path,
        branch: &str,
        commit: &str,
    ) -> Result<(), ToolError> {
        let actual = self.read(cwd, &["symbolic-ref", "--quiet", "HEAD"]).await?;
        if actual != format!("refs/heads/{branch}").as_bytes() {
            return Err(invalid("checkout no longer matches the recorded branch"));
        }
        self.commit_at(cwd, commit).await
    }

    pub(super) async fn same_ref(&self, cwd: &Path, branch: &str) -> Result<bool, ToolError> {
        let reference = format!("refs/heads/{branch}");
        let (status, _) = self
            .query(cwd, &["show-ref", "--verify", "--quiet", &reference])
            .await?;
        predicate(status)
    }

    pub(super) async fn ancestor(
        &self,
        cwd: &Path,
        older: &str,
        newer: &str,
    ) -> Result<bool, ToolError> {
        let (status, _) = self
            .query(cwd, &["merge-base", "--is-ancestor", older, newer])
            .await?;
        predicate(status)
    }

    pub(super) async fn clean(
        &self,
        checkout: &Checkout,
        including_ignored: bool,
    ) -> Result<(), ToolError> {
        self.clean_status(checkout, including_ignored, "--ignore-submodules=none")
            .await
    }

    pub(super) async fn result_clean(&self, checkout: &Checkout) -> Result<(), ToolError> {
        // Git status can launch a configured clean filter and inspect nested
        // repositories. Terminal result inspection has no process allowance.
        let (status, _) = self
            .query(
                &checkout.root,
                &[
                    "config",
                    "--name-only",
                    "--get-regexp",
                    r"^filter\..*\.(clean|process)$",
                ],
            )
            .await?;
        if predicate(status)? {
            return Err(invalid(
                "verify checkout cleanliness manually because Git clean filters are configured",
            ));
        }
        self.clean_status(checkout, false, "--ignore-submodules=dirty")
            .await
    }

    async fn clean_status(
        &self,
        checkout: &Checkout,
        including_ignored: bool,
        submodules: &str,
    ) -> Result<(), ToolError> {
        for state in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
            "BISECT_START",
        ] {
            if entry_exists(&checkout.git_dir.join(state))? {
                return Err(invalid("checkout has a Git operation in progress"));
            }
        }
        let mut args = vec![
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            submodules,
        ];
        if including_ignored {
            args.push("--ignored=matching");
        }
        let (status, data) = self.query(&checkout.root, &args).await?;
        if !status.success() || !data.is_empty() {
            let message = if including_ignored {
                "child checkout contains changed, untracked, or ignored files"
            } else {
                "checkout contains uncommitted or untracked changes"
            };
            return Err(invalid(message));
        }
        self.check_index_visibility(&checkout.root).await
    }

    async fn check_index_visibility(&self, cwd: &Path) -> Result<(), ToolError> {
        self.within_deadline(async {
            let (mut process, _group) = self.start_query(cwd, &["ls-files", "-v", "-z"])?;
            let mut output = process.stdout.take().expect("piped git stdout");
            let mut first = true;
            let mut chunk = [0u8; 8192];
            loop {
                let size = output.read(&mut chunk).await?;
                if size == 0 {
                    break;
                }
                for &byte in &chunk[..size] {
                    if first && (byte == b'S' || byte.is_ascii_lowercase()) {
                        return Err(invalid(
                            "checkout has skip-worktree or assume-unchanged index entries",
                        ));
                    }
                    first = byte == 0;
                }
            }
            if !process.wait().await?.success() || !first {
                return Err(invalid("could not verify Git index visibility"));
            }
            Ok(())
        })
        .await?
    }

    pub(super) async fn change(
        &self,
        args: Vec<OsString>,
        cwd: &Path,
    ) -> Result<ToolResult, ToolError> {
        check_cancelled(&self.cancellation)?;
        let timeout = self.deadline.saturating_duration_since(Instant::now());
        if timeout == Duration::ZERO {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Git operation timed out").into());
        }
        let mut context = self.context.clone();
        context.cwd = cwd.to_owned();
        let frame = super::super::gate::encode_argv_gate(&self.program, &self.argv(args))?;
        super::super::shell::execute_gated(
            frame,
            &context,
            self.cancellation.clone(),
            Some(timeout),
            true,
            super::super::shell::GateSource::Git,
        )
        .await
    }
}

fn predicate(status: ExitStatus) -> Result<bool, ToolError> {
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(invalid("Git could not verify the recorded reference")),
    }
}
