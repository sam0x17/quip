//! The route-path `claude auth status --json` check for an Anthropic profile
//! on disk (EP §4.2.4 step 3, CT §3.1).
//!
//! Claude Code uses its claude.ai login ahead of a profile that only an
//! `active_config` file or the default profile chooses, so the resolver
//! holds such a profile back and the daemon asks `claude` which login it
//! uses. The answer is kept per binary (path, size, modification time),
//! config dir and environment: an answer for [`ANSWER_TTL`], a failure for
//! [`RETRY_FAILURE_AFTER`]. Concurrent first asks for one key wait for one
//! run, off the Tokio worker. The Claude-session transport refines
//! `claude.no_usable_credential` with the same answers (CT §3.1), and
//! forgets a config dir's once a step there was refused for its login.

use super::codex::{Binary, off_the_worker};
use super::lock;
use quip_external_config::{
    EnvView, SpawnError, Spawner,
    claude::{
        auth_status::{self, AuthStatus, AuthStatusError},
        credentials::ClaudeConfig,
    },
    spawn::find_program,
};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long an answer stands (CT §3.1).
pub(crate) const ANSWER_TTL: Duration = Duration::from_secs(10 * 60);
/// How long a failed run is answered from memory before it runs again.
pub(crate) const RETRY_FAILURE_AFTER: Duration = Duration::from_secs(30);
/// The most keys kept at once; past it the memory starts over.
const MAX_KEYS: usize = 64;

type Outcome = Result<AuthStatus, AuthStatusError>;
type Slot = Arc<Mutex<Option<(Outcome, Instant)>>>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    binary: Binary,
    config_dir: PathBuf,
    /// Two keyed digests of the environment's variables.
    environment: (u64, u64),
}

/// The daemon's route-path answers.
pub(crate) struct ProfileChecks {
    answers: Mutex<HashMap<Key, Slot>>,
    digests: (RandomState, RandomState),
    answer_ttl: Duration,
    retry_after: Duration,
}

impl Default for ProfileChecks {
    fn default() -> Self {
        Self::with_times(ANSWER_TTL, RETRY_FAILURE_AFTER)
    }
}

impl ProfileChecks {
    pub(crate) fn with_times(answer_ttl: Duration, retry_after: Duration) -> Self {
        Self {
            answers: Mutex::default(),
            digests: (RandomState::new(), RandomState::new()),
            answer_ttl,
            retry_after,
        }
    }

    /// What `claude auth status --json` says for `view`, through `spawner`
    /// (which must allow explicit queries), from memory while it stands.
    /// Its stderr is scrubbed with `config`'s secrets.
    pub(crate) fn ask(
        &self,
        spawner: &dyn Spawner,
        config: &ClaudeConfig,
        view: &EnvView,
        config_dir: &Path,
    ) -> Outcome {
        let run = || auth_status::check(spawner, view, &config.scrubber(view));
        let Some(program) = find_program("claude", view) else {
            return Err(AuthStatusError::Spawn(SpawnError::NotFound));
        };
        let Some(binary) = Binary::of(&program) else {
            return off_the_worker(run);
        };
        let key = Key {
            binary,
            config_dir: config_dir.to_owned(),
            environment: (
                self.digest(&self.digests.0, view),
                self.digest(&self.digests.1, view),
            ),
        };
        let slot = {
            let mut answers = lock(&self.answers);
            if !answers.contains_key(&key) && answers.len() >= MAX_KEYS {
                answers.clear();
            }
            Arc::clone(answers.entry(key).or_default())
        };
        if let Ok(answer) = slot.try_lock()
            && let Some((outcome, _)) = answer.as_ref().filter(|answer| self.stands(answer))
        {
            return outcome.clone();
        }
        off_the_worker(|| {
            // The slot stays locked through the run, so a concurrent first
            // ask waits for this answer instead of starting its own.
            let mut answer = lock(&slot);
            if let Some((outcome, _)) = answer.as_ref().filter(|answer| self.stands(answer)) {
                return outcome.clone();
            }
            let outcome = run();
            *answer = Some((outcome.clone(), Instant::now()));
            outcome
        })
    }

    /// Forgets every answer, so the next ask runs `claude auth status`
    /// again (EP §6.5's Recheck).
    pub(crate) fn clear(&self) {
        lock(&self.answers).clear();
    }

    /// Forgets the answers for `config_dir`, whatever the binary and
    /// environment: a Claude-session step there was refused for its login
    /// (CT §3.1).
    pub(crate) fn forget(&self, config_dir: &Path) {
        lock(&self.answers).retain(|key, _| key.config_dir != config_dir);
    }

    fn stands(&self, (outcome, at): &(Outcome, Instant)) -> bool {
        let ttl = if outcome.is_ok() {
            self.answer_ttl
        } else {
            self.retry_after
        };
        at.elapsed() < ttl
    }

    fn digest(&self, state: &RandomState, view: &EnvView) -> u64 {
        let mut hasher = state.build_hasher();
        for (name, value) in view.iter() {
            name.hash(&mut hasher);
            value.hash(&mut hasher);
        }
        hasher.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_external_config::{CliQuery, scrub::Scrubber};
    use quip_external_config::{ExplicitOutput, ExplicitQuery, Platform, RealFs, SpawnOutput};
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// Answers the explicit query with `stdout` and counts the runs.
    struct Counting {
        runs: AtomicUsize,
        stdout: Option<&'static str>,
    }

    impl Spawner for Counting {
        fn run(&self, _: CliQuery, _: &EnvView) -> Result<SpawnOutput, SpawnError> {
            Err(SpawnError::NotAllowed)
        }

        fn run_explicit(
            &self,
            query: ExplicitQuery,
            _: &EnvView,
            _: &Scrubber<'_>,
        ) -> Result<ExplicitOutput, SpawnError> {
            assert_eq!(query, ExplicitQuery::ClaudeAuthStatus);
            self.runs.fetch_add(1, SeqCst);
            match self.stdout {
                Some(stdout) => Ok(ExplicitOutput {
                    status: Some(0),
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: String::new(),
                }),
                None => Err(SpawnError::TimedOut),
            }
        }
    }

    /// Claude Code 2.1.340's answer for a claude.ai login, as recorded in
    /// the repository's `fixtures/claude-2.1.341/auth-status/claude-ai.json`,
    /// which the package does not ship.
    const CLAUDE_AI: &str = r#"{
  "loggedIn": true,
  "authMethod": "claude.ai",
  "apiProvider": "firstParty",
  "analyticsDisabled": true,
  "projectsDirectory": "/home/u/.claude/projects",
  "configDirectory": "/home/u/.claude",
  "loginExpiresAt": null,
  "consoleProfileSignInOffered": true,
  "email": null,
  "orgId": null,
  "orgName": null,
  "subscriptionType": "max",
  "storedClaudeAiLogin": true,
  "planTier": "max_other"
}"#;

    fn setup() -> (tempfile::TempDir, EnvView, ClaudeConfig) {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let program = bin.join("claude");
        std::fs::write(&program, "#!/bin/sh\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let view = EnvView::from_vars([
            ("PATH", bin.to_str().unwrap()),
            ("HOME", home.to_str().unwrap()),
        ]);
        let config = ClaudeConfig::load(&RealFs, &home.join(".claude"), Platform::current(), &view);
        (root, view, config)
    }

    #[test]
    fn an_answer_stands_for_its_key_and_a_failure_runs_again() {
        let (root, view, config) = setup();
        let dir = root.path().join("home/.claude");
        let checks = ProfileChecks::default();
        let answering = Counting {
            runs: AtomicUsize::new(0),
            stdout: Some(CLAUDE_AI),
        };
        for _ in 0..3 {
            let status = checks.ask(&answering, &config, &view, &dir).unwrap();
            assert_eq!(status.auth_method, "claude.ai");
        }
        assert_eq!(answering.runs.load(SeqCst), 1);
        // Another config dir or environment asks again.
        checks
            .ask(&answering, &config, &view, &root.path().join("other"))
            .unwrap();
        let changed = view.clone().with("ANTHROPIC_CONFIG_DIR", "/elsewhere");
        checks.ask(&answering, &config, &changed, &dir).unwrap();
        assert_eq!(answering.runs.load(SeqCst), 3);
        // So does a changed binary.
        std::fs::write(root.path().join("bin/claude"), "#!/bin/sh\nexit 2\n").unwrap();
        checks.ask(&answering, &config, &view, &dir).unwrap();
        assert_eq!(answering.runs.load(SeqCst), 4);

        // A failure is kept briefly, then the check runs again.
        let failing = Counting {
            runs: AtomicUsize::new(0),
            stdout: None,
        };
        let checks = ProfileChecks::with_times(ANSWER_TTL, Duration::ZERO);
        for _ in 0..2 {
            assert_eq!(
                checks.ask(&failing, &config, &view, &dir),
                Err(AuthStatusError::Spawn(SpawnError::TimedOut))
            );
        }
        assert_eq!(failing.runs.load(SeqCst), 2);
        let checks = ProfileChecks::default();
        for _ in 0..2 {
            checks.ask(&failing, &config, &view, &dir).unwrap_err();
        }
        assert_eq!(failing.runs.load(SeqCst), 3);
        // An expired answer runs again too.
        let checks = ProfileChecks::with_times(Duration::ZERO, RETRY_FAILURE_AFTER);
        checks.ask(&answering, &config, &view, &dir).unwrap();
        checks.ask(&answering, &config, &view, &dir).unwrap();
        assert_eq!(answering.runs.load(SeqCst), 6);
    }

    #[test]
    fn without_claude_on_path_nothing_runs() {
        let (root, _, config) = setup();
        let view = EnvView::from_vars([("PATH", "/nonexistent")]);
        let counting = Counting {
            runs: AtomicUsize::new(0),
            stdout: Some(CLAUDE_AI),
        };
        assert_eq!(
            ProfileChecks::default().ask(&counting, &config, &view, root.path()),
            Err(AuthStatusError::Spawn(SpawnError::NotFound))
        );
        assert_eq!(counting.runs.load(SeqCst), 0);
    }
}
